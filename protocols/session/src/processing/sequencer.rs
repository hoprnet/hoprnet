//! This module defines the [`Sequencer`] stream adaptor.

use std::{
    collections::BinaryHeap,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tracing::instrument;

use crate::{
    processing::reorder::{ABANDONED_MEMORY, SharedReorder},
    protocol::{FrameId, OrderedFrame},
};

/// Floor on a gap timer, so a gap already past its wait still yields to the runtime once.
const MIN_GAP_WAIT: Duration = Duration::from_millis(1);

/// The timer a [`Sequencer`] waits on while the frame due next is missing.
///
/// A gap opens for almost every frame that arrives out of order, and each `futures_time` timer is a
/// new `async-io` timer whose creation wakes the `async-io` thread. So the timer is armed lazily:
/// while it is due no later than a new wait asks for, it is left as it is, and the wait is worked
/// out again when it fires.
#[pin_project::pin_project]
struct GapTimer {
    #[pin]
    sleep: futures_time::task::Sleep,
    /// When the timer fires at the latest, as long as it was armed for a wait by [`GapTimer::new`] or
    /// [`GapTimer::fire_within`].
    armed_for: Option<Instant>,
}

impl GapTimer {
    fn new(wait: Duration) -> Self {
        Self {
            sleep: futures_time::task::sleep(wait.into()),
            armed_for: Some(Instant::now() + wait),
        }
    }

    /// Starts the last wait again after the timer has fired. The next [`GapTimer::fire_within`]
    /// replaces it.
    fn rearm(self: Pin<&mut Self>) {
        use futures_time::future::Timer;

        let this = self.project();
        this.sleep.reset_timer();
        *this.armed_for = None;
    }

    /// Makes the timer fire no later than `wait` from now. It may fire earlier.
    fn fire_within(self: Pin<&mut Self>, wait: Duration) {
        let mut this = self.project();
        let wanted = Instant::now() + wait;
        if this.armed_for.is_some_and(|armed| armed <= wanted) {
            return;
        }
        this.sleep.set(futures_time::task::sleep(wait.into()));
        // Taken after the sleep exists, so that the sleep is never due later than this.
        *this.armed_for = Some(Instant::now() + wait);
    }
}

impl Future for GapTimer {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.project().sleep.poll(cx).map(|_| ())
    }
}

/// A run of consecutive frame ids that a [`Sequencer`] gave up on, in a single step.
///
/// A frame far ahead of the one due next leaves a gap of any length, up to the whole [`FrameId`]
/// range. A run is reported as one item, so the cost of giving up on a gap does not grow with its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("frames {first} to {last} have expired or have been discarded")]
pub struct DiscardedFrames {
    /// The first frame id of the run.
    pub first: FrameId,
    /// The last frame id of the run, never less than [`Self::first`].
    pub last: FrameId,
}

impl DiscardedFrames {
    /// A run of a single frame.
    fn single(id: FrameId) -> Self {
        Self { first: id, last: id }
    }

    /// The number of frame ids in the run.
    ///
    /// Cannot overflow: a run starts at frame 1 or later.
    pub fn count(&self) -> u32 {
        self.last - self.first + 1
    }
}

/// An item that knows which [`FrameId`] it holds a place for.
///
/// The [`Sequencer`] needs it to skip to the first frame it has, which comparing against a
/// [`FrameId`] cannot tell it.
pub trait Sequenced {
    /// The id of the frame this item holds.
    fn frame_id(&self) -> FrameId;

    /// If this item carries a termination signal (EOF), strips any stale payload and returns the
    /// stripped terminating item so the reader still receives EOF even when buffered data exceeded
    /// `max_item_age`. Returns `None` for ordinary non-terminating items.
    fn into_terminating_marker(self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
}

impl Sequenced for FrameId {
    fn frame_id(&self) -> FrameId {
        *self
    }
}

impl Sequenced for OrderedFrame {
    fn frame_id(&self) -> FrameId {
        self.0.frame_id
    }

    fn into_terminating_marker(mut self) -> Option<Self> {
        if self.0.is_terminating {
            self.0.data = Box::new([]);
            Some(self)
        } else {
            None
        }
    }
}

/// Buffer entry pairing an item with when it entered the buffer.
///
/// Ordering delegates entirely to `item`, so the heap behaves exactly as before; `buffered_at`
/// exists only to age the entry out.
#[derive(Clone, Copy, Debug)]
struct Buffered<T> {
    item: T,
    buffered_at: Instant,
}

impl<T: PartialEq> PartialEq for Buffered<T> {
    fn eq(&self, other: &Self) -> bool {
        self.item.eq(&other.item)
    }
}

impl<T: Eq> Eq for Buffered<T> {}

impl<T: PartialOrd> PartialOrd for Buffered<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.item.partial_cmp(&other.item)
    }
}

impl<T: Ord> Ord for Buffered<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.item.cmp(&other.item)
    }
}

impl<T: PartialOrd<FrameId>> PartialEq<FrameId> for Buffered<T> {
    fn eq(&self, other: &FrameId) -> bool {
        self.item.partial_cmp(other) == Some(std::cmp::Ordering::Equal)
    }
}

impl<T: PartialOrd<FrameId>> PartialOrd<FrameId> for Buffered<T> {
    fn partial_cmp(&self, other: &FrameId) -> Option<std::cmp::Ordering> {
        self.item.partial_cmp(other)
    }
}

/// Sequencer is an adaptor for streams, that yield elements that have a natural ordering and
/// can be compared with [`FrameId`] and puts them in the correct sequence starting with
/// `FrameId` equal to 1.
///
/// Sequencer internally maintains a `FrameId` to be yielded next, polls the underlying stream
/// and yields elements only when they match the next `FrameId` to be yielded, incrementing the
/// value on each yield.
///
/// The Sequencer takes to arguments: `max_wait` and `capacity`:
///
/// The `max_wait` indicates the maximum amount of time to wait for a certain `FrameId` to
/// be yielded from the underlying stream. Each gap is timed from when the frame behind it was
/// buffered, so gaps queued behind one another drain together rather than one `max_wait` each.
/// If this does not happen, the Sequencer yields an error naming the run of frames it gave up on:
/// one item per run, however long the run is. With `max_frames_behind_gap`, a gap can go in two runs.
///
/// The `capacity` parameter sets the maximum number of buffered elements inside the Sequencer.
/// If this value is reached, the Sequencer will stop polling the underlying stream, waiting for the
/// next element to expire.
///
/// By definition, Sequencer is a fallible stream, yielding either `Ok(Item)`, `Err(`[`DiscardedFrames`]`)`
/// or `Ok(None)` when the underlying stream is closed and no more elements can be yielded.
///
/// Use [`SequencerExt`] methods to turn a stream into a sequenced stream.
#[must_use = "streams do nothing unless polled"]
#[pin_project::pin_project]
pub struct Sequencer<S: futures::Stream> {
    #[pin]
    inner: S,
    #[pin]
    timer: GapTimer,
    buffer: BinaryHeap<std::cmp::Reverse<Buffered<S::Item>>>,
    next_id: FrameId,
    max_wait: Duration,
    /// Anti-bufferbloat bound: items buffered longer than this are dropped, not emitted, so a
    /// stall shows up as loss rather than a latency tail. `None` disables it.
    max_item_age: Option<Duration>,
    /// Head-of-line bound: abandon the frame due next once the sequence has advanced this far
    /// past it, rather than holding everything for `max_wait`. `None` disables it.
    max_frames_behind_gap: Option<usize>,
    /// Waits on a gap only as long as the reordering seen supports, when set.
    reorder: Option<SharedReorder>,
    state: State,
}

impl<S> Sequencer<S>
where
    S: futures::Stream,
    S::Item: Ord + PartialOrd<FrameId> + Sequenced,
{
    /// Creates a new instance, wrapping the given `inner` Segment sink.
    ///
    /// The `frame_size` value will be clamped into the `[C, (C - SessionMessage::SEGMENT_OVERHEAD) * SeqIndicator::MAX
    /// + 1]` interval.
    fn new(
        inner: S,
        max_wait: Duration,
        capacity: usize,
        max_item_age: Option<Duration>,
        max_frames_behind_gap: Option<usize>,
        reorder: Option<SharedReorder>,
        first_frame_id: FrameId,
    ) -> Self {
        assert!(capacity > 0, "capacity should be positive");
        Self {
            inner,
            buffer: BinaryHeap::with_capacity(capacity),
            timer: GapTimer::new(max_wait.max(MIN_GAP_WAIT)),
            next_id: first_frame_id,
            max_wait,
            // A buffered frame must never be discarded for age before the gap wait that held it
            // has expired (#8832): clamp positive `max_item_age` to at least `max_wait`.
            max_item_age: max_item_age.filter(|age| !age.is_zero()).map(|age| age.max(max_wait)),
            // Zero would abandon the frame due next before anything had arrived to justify it,
            // turning every momentary gap into loss. One later frame is the strictest evidence
            // that still *is* evidence.
            max_frames_behind_gap: max_frames_behind_gap.map(|n| n.max(1)),
            reorder,
            state: State::Polling,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Polling,
    BufferUpdated,
    Done,
}

impl<S> futures::Stream for Sequencer<S>
where
    S: futures::Stream,
    S::Item: Ord + PartialOrd<FrameId> + Sequenced,
{
    type Item = Result<S::Item, DiscardedFrames>;

    #[instrument(name = "Sequencer::poll_next", level = "trace", skip(self, cx), fields(next_frame_id = self.next_id, state = ?self.state))]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.next_id == 0 {
            tracing::debug!("end of frame sequence reached");
            return Poll::Ready(None);
        }

        loop {
            match *this.state {
                State::Polling => {
                    if this.buffer.len() < this.buffer.capacity() {
                        // We still have capacity available, poll the underlying stream
                        let stream_poll = this.inner.as_mut().poll_next(cx);

                        // Only poll timer if there's something in the buffer
                        let timer_poll = if !this.buffer.is_empty() {
                            let poll = this.timer.as_mut().poll(cx);
                            if poll.is_ready() {
                                this.timer.as_mut().rearm();
                            }
                            poll
                        } else {
                            Poll::Pending
                        };

                        match (stream_poll, timer_poll) {
                            (Poll::Pending, Poll::Pending) => {
                                tracing::trace!("pending");
                                *this.state = State::Polling;
                                return Poll::Pending;
                            }
                            (Poll::Ready(Some(item)), _) => {
                                if item.lt(this.next_id) {
                                    // Do not accept older frame ids. A frame whose gap was given up
                                    // is reordering the wait did not cover, and lengthens it.
                                    let now = Instant::now();
                                    match this.reorder.as_ref().and_then(|reorder| {
                                        (1..=ABANDONED_MEMORY as FrameId)
                                            .map(|back| this.next_id.wrapping_sub(back))
                                            .find(|id| item.eq(id))
                                            .and_then(|id| reorder.late(id, now))
                                            .map(|late| (reorder, late))
                                    }) {
                                        Some((reorder, late)) => {
                                            tracing::debug!(
                                                late_ms = late.as_millis() as u64,
                                                "frame came after its gap was given up"
                                            );
                                            reorder.record(now, late);
                                        }
                                        None => tracing::debug!(
                                            frame_id = item.frame_id(),
                                            next_id = *this.next_id,
                                            "dropping old item"
                                        ),
                                    }
                                    *this.state = State::Polling;
                                } else {
                                    // The frame due next closes its gap: how long it came after the
                                    // earliest frame waiting behind it is the reordering it took.
                                    if let Some(reorder) = this.reorder.as_ref()
                                        && item.eq(this.next_id)
                                        && let Some(behind_since) = this.buffer.iter().map(|b| b.0.buffered_at).min()
                                    {
                                        let now = Instant::now();
                                        reorder.record(now, now.duration_since(behind_since));
                                    }
                                    // Push new item to the buffer
                                    tracing::trace!("new item");
                                    this.buffer.push(std::cmp::Reverse(Buffered {
                                        item,
                                        buffered_at: Instant::now(),
                                    }));
                                    *this.state = State::BufferUpdated;
                                }
                            }
                            (Poll::Ready(None), _) => {
                                tracing::trace!(len = this.buffer.len(), "stream is done");
                                *this.state = State::Done
                            }
                            (_, Poll::Ready(_)) => {
                                // Simulate buffer update when the timer elapses
                                tracing::trace!("timer elapsed");
                                *this.state = State::BufferUpdated;
                            }
                        }
                    } else {
                        // Simulate buffer update when at capacity
                        tracing::warn!("sequencer buffer is full");
                        *this.state = State::BufferUpdated;
                    }
                }
                State::BufferUpdated => {
                    // The buffer has been updated, check if we can yield something
                    if let Some(next) = this.buffer.peek().map(|item| &item.0) {
                        let max_wait = this
                            .reorder
                            .as_ref()
                            .map_or(*this.max_wait, |reorder| reorder.wait(Instant::now(), *this.max_wait));
                        if next.eq(this.next_id) {
                            let stale = this
                                .max_item_age
                                .is_some_and(|max_age| next.buffered_at.elapsed() >= max_age);

                            *this.next_id = this.next_id.wrapping_add(1);
                            *this.state = State::BufferUpdated;

                            // Anti-bufferbloat: the frame is the one due next, but it has been held
                            // so long that delivering it would only add latency. Preserve any
                            // termination signal (EOF) stripped of stale payload; otherwise report
                            // the frame as discarded — the same signal the consumer already handles
                            // for a lost frame.
                            if stale {
                                let discarded = this.next_id.wrapping_sub(1);
                                let entry = this.buffer.pop().expect("peeked element must exist").0;
                                if let Some(marker) = entry.item.into_terminating_marker() {
                                    tracing::trace!(discarded, "preserving terminating marker on stale frame");
                                    return Poll::Ready(Some(Ok(marker)));
                                }
                                if let Some(reorder) = this.reorder.as_ref() {
                                    reorder.note_abandoned(discarded, entry.buffered_at);
                                }
                                tracing::trace!(discarded, "discard frame that exceeded max age");
                                return Poll::Ready(Some(Err(DiscardedFrames::single(discarded))));
                            }

                            tracing::trace!("emit next frame");

                            return Poll::Ready(this.buffer.pop().map(|item| Ok(item.0.item)));
                        } else if next.lt(this.next_id) {
                            // A copy of a frame that was already emitted, as a retransmission can leave.
                            // It could never be emitted itself, and left at the head it would keep the
                            // frames behind it from ever being reached.
                            tracing::debug!(frame_id = next.item.frame_id(), "dropping copy of an emitted frame");
                            this.buffer.pop();
                            continue;
                        // Each gap waits `max_wait` from the arrival of the frame right behind it, so
                        // emissions in between don't push it back: K gaps left by one outage drain
                        // together instead of one per `max_wait`.
                        } else if let Some(resume_at) = give_up_at(
                            *this.next_id,
                            next.item.frame_id(),
                            next.buffered_at.elapsed() >= max_wait,
                            this.buffer.len(),
                            this.buffer.capacity(),
                            *this.max_frames_behind_gap,
                        ) {
                            // Decided at one instant, with nothing polled or emitted in between, so the
                            // whole run goes at once.
                            let discarded = DiscardedFrames {
                                first: *this.next_id,
                                last: resume_at - 1,
                            };
                            *this.next_id = resume_at;
                            *this.state = State::BufferUpdated;

                            tracing::trace!(discarded.first, discarded.last, "discard frames");
                            // Only the latest `ABANDONED_MEMORY` abandoned ids are remembered, so the
                            // earlier ids of a long run are not worth noting at all.
                            let behind_since = next.buffered_at;
                            if let Some(reorder) = this.reorder.as_ref() {
                                let remembered_from = discarded
                                    .last
                                    .saturating_sub(ABANDONED_MEMORY as FrameId - 1)
                                    .max(discarded.first);
                                for id in remembered_from..=discarded.last {
                                    reorder.note_abandoned(id, behind_since);
                                }
                            }

                            return Poll::Ready(Some(Err(discarded)));
                        }
                        let remaining = max_wait.saturating_sub(next.buffered_at.elapsed());
                        // The floor only stands in for a deadline already past, so a sub-millisecond
                        // `max_wait` is kept as configured.
                        let wait = if remaining.is_zero() { MIN_GAP_WAIT } else { remaining };
                        this.timer.as_mut().fire_within(wait);
                    } else {
                        tracing::trace!("buffer is empty");
                    }

                    // Nothing to yield, keep on polling
                    *this.state = State::Polling;
                }
                State::Done => {
                    // The underlying stream is done, drain what we have in the internal buffer
                    return if let Some(next) = this.buffer.peek().map(|item| &item.0) {
                        if next.lt(this.next_id) {
                            tracing::debug!(
                                frame_id = next.item.frame_id(),
                                next_id = *this.next_id,
                                "dropping old item when done"
                            );
                            this.buffer.pop();
                            continue;
                        } else if next.eq(this.next_id) {
                            let stale = this
                                .max_item_age
                                .is_some_and(|max_age| next.buffered_at.elapsed() >= max_age);

                            *this.next_id = this.next_id.wrapping_add(1);

                            if stale {
                                let discarded = this.next_id.wrapping_sub(1);
                                let entry = this.buffer.pop().expect("peeked element must exist").0;
                                if let Some(marker) = entry.item.into_terminating_marker() {
                                    tracing::trace!(
                                        discarded,
                                        "preserving terminating marker on stale frame when done"
                                    );
                                    return Poll::Ready(Some(Ok(marker)));
                                }
                                tracing::trace!(discarded, "discard frame that exceeded max age when done");
                                return Poll::Ready(Some(Err(DiscardedFrames::single(discarded))));
                            }

                            tracing::trace!("emit next frame when done");

                            Poll::Ready(this.buffer.pop().map(|item| Ok(item.0.item)))
                        } else {
                            let discarded = DiscardedFrames {
                                first: *this.next_id,
                                last: next.item.frame_id() - 1,
                            };
                            *this.next_id = next.item.frame_id();
                            tracing::trace!(discarded.first, discarded.last, "discard frames when done");

                            Poll::Ready(Some(Err(discarded)))
                        }
                    } else {
                        tracing::trace!("buffer is empty and done");
                        Poll::Ready(None)
                    };
                }
            }
        }
    }
}

/// Decides whether to give up on the frames missing between `next_id`, the frame due next, and `head`,
/// the lowest frame buffered, and if so, returns the first frame id that is not given up on: `head`, or
/// a little before it when only the distance decided.
///
/// `timed_out` is whether the frame at `head` has already waited the gap wait out.
fn give_up_at(
    next_id: FrameId,
    head: FrameId,
    timed_out: bool,
    buffered: usize,
    capacity: usize,
    max_frames_behind_gap: Option<usize>,
) -> Option<FrameId> {
    // Time or room has run out, which is true of the whole gap alike.
    if timed_out || buffered == capacity {
        return Some(head);
    }

    // The sequence has moved far enough past the gap to conclude the missing frame was lost
    // rather than reordered. Waiting out `max_wait` cannot change that verdict, and on a session
    // with no retransmission nothing else can either.
    let n = max_frames_behind_gap?;

    // Two readings of the same evidence, because each is blind where the other sees. The count
    // catches a run of frames arriving behind the gap. The distance catches the case that
    // actually dominates under loss: the frames in between never completed, so they never reach
    // the sequencer and the buffer stays nearly empty however far the sender has moved on.
    if buffered >= n {
        return Some(head);
    }

    // Saturating, not `as`: the bound is configuration, and a value past `FrameId`'s range would
    // wrap into a small threshold rather than a large one.
    let window = FrameId::try_from(n).unwrap_or(FrameId::MAX).saturating_sub(1);
    // A missing frame is lost once the sequence is more than `window` frames past it. The last
    // `window` frames before `head` are still inside the reordering window, so they keep waiting
    // for the timeout.
    (head > next_id.saturating_add(window)).then(|| head - window)
}

/// How a [`Sequencer`] decides to stop waiting for a frame that has not arrived.
///
/// Grouped rather than passed positionally: the two stopping rules below answer different
/// questions, and a bare list of `Duration`/`Option<usize>` arguments at the call site gives no
/// hint which is which.
#[derive(Clone, Copy, Debug)]
pub struct SequencerConfig {
    /// Longest the frame due next is waited for before it is abandoned.
    pub max_wait: Duration,
    /// Maximum number of buffered items.
    pub capacity: usize,
    /// Discards items buffered longer than this instead of emitting them late; `None` disables.
    ///
    /// Positive values are clamped to at least [`Self::max_wait`] so a buffered item is never
    /// discarded for age before the gap wait holding it has expired.
    pub max_item_age: Option<Duration>,
    /// Abandons the frame due next once this many later frames are already waiting behind it.
    ///
    /// `None` waits out [`Self::max_wait`] regardless of how much has piled up, which is correct
    /// only when the missing frame can still be recovered. On a session without retransmission it
    /// cannot: the wait is for something that is never coming, and everything already received is
    /// held behind it for the full duration.
    ///
    /// Counting later frames rather than watching a clock makes the decision on evidence. One or
    /// two frames arriving ahead is ordinary reordering across paths of differing latency; a queue
    /// building up behind a gap is a frame that was lost.
    pub max_frames_behind_gap: Option<usize>,
    /// Waits on a gap only as long as the reordering this sequence has shown supports: twice the
    /// deepest of the last minute, at least 250 ms, at most [`Self::max_wait`], and all of
    /// [`Self::max_wait`] before any reordering is seen.
    ///
    /// For a sequence that is not retransmitted. `max_wait` is sized for the worst a deployment
    /// may see, so a frame lost on a sequence whose frames arrive within a few hundred
    /// milliseconds of each other holds everything behind it for seconds, waiting for something
    /// that is never coming. A frame that comes after its gap was given up lengthens the wait.
    pub adapt_to_reordering: bool,
    /// The first frame id of the sequence; `None` (the default) starts at 1.
    ///
    /// Everything below it is an old item and is dropped (terminating frames included, see
    /// [`SessionSocketConfig::stream_base`](crate::SessionSocketConfig::stream_base)). Must lie in
    /// `1..=`[`MAX_STREAM_BASE`](crate::MAX_STREAM_BASE); the socket validates it.
    pub stream_base: Option<FrameId>,
}

/// Stream extensions methods for item sequencing.
pub trait SequencerExt: futures::Stream {
    /// Attaches a [`Sequencer`] to the underlying stream, given the item `timeout` and `capacity`
    /// of items.
    fn sequencer(self, timeout: Duration, capacity: usize) -> Sequencer<Self>
    where
        Self::Item: Ord + PartialOrd<FrameId> + Sequenced,
        Self: Sized,
    {
        Sequencer::new(self, timeout, capacity, None, None, None, 1)
    }

    /// As [`SequencerExt::sequencer`], but discards items buffered longer than `max_item_age`
    /// instead of emitting them late.
    fn sequencer_with_max_age(
        self,
        timeout: Duration,
        capacity: usize,
        max_item_age: Option<Duration>,
    ) -> Sequencer<Self>
    where
        Self::Item: Ord + PartialOrd<FrameId> + Sequenced,
        Self: Sized,
    {
        Sequencer::new(self, timeout, capacity, max_item_age, None, None, 1)
    }

    /// As [`SequencerExt::sequencer`], with every stopping rule stated explicitly.
    fn sequencer_with(self, cfg: SequencerConfig) -> Sequencer<Self>
    where
        Self::Item: Ord + PartialOrd<FrameId> + Sequenced,
        Self: Sized,
    {
        self.sequencer_sharing(cfg, None)
    }

    /// As [`SequencerExt::sequencer_with`], adapting the gap wait to a window of reordering that
    /// others record into as well (the Session's reassembler) when
    /// [`SequencerConfig::adapt_to_reordering`] is set; with `reorder` `None`, the window holds this
    /// sequencer's own samples alone.
    fn sequencer_sharing(self, cfg: SequencerConfig, reorder: Option<SharedReorder>) -> Sequencer<Self>
    where
        Self::Item: Ord + PartialOrd<FrameId> + Sequenced,
        Self: Sized,
    {
        Sequencer::new(
            self,
            cfg.max_wait,
            cfg.capacity,
            cfg.max_item_age,
            cfg.max_frames_behind_gap,
            cfg.adapt_to_reordering.then(|| reorder.unwrap_or_default()),
            cfg.stream_base.unwrap_or(1),
        )
    }
}

impl<T: ?Sized> SequencerExt for T where T: futures::Stream {}

#[cfg(test)]
mod tests {
    use anyhow::Context as _;
    use futures::{SinkExt, StreamExt, TryStreamExt, pin_mut};
    use futures_time::future::FutureExt;

    use super::*;
    use crate::processing::reorder::ReorderConfig;

    #[tokio::test]
    async fn gap_timer_is_left_alone_while_it_is_due_early_enough() -> anyhow::Result<()> {
        let mut timer = std::pin::pin!(GapTimer::new(Duration::from_millis(50)));
        let armed = timer.armed_for.context("a new timer is armed for its wait")?;

        // A wait that ends later than the armed timer does not arm a new one.
        timer.as_mut().fire_within(Duration::from_secs(5));
        assert_eq!(timer.armed_for, Some(armed));

        // A wait that ends earlier does.
        timer.as_mut().fire_within(Duration::from_millis(5));
        let earlier = timer.armed_for.context("armed for the shorter wait")?;
        assert!(earlier < armed);

        // It fires for the shorter wait: well before the 5 s of the wait that was not armed.
        timer
            .as_mut()
            .timeout(futures_time::time::Duration::from_secs(2))
            .await
            .context("the timer must fire for the shorter wait")?;

        // After firing, the timer runs again as a backstop and the next wait is armed exactly.
        timer.as_mut().rearm();
        assert_eq!(timer.armed_for, None);
        timer.as_mut().fire_within(Duration::from_secs(5));
        assert!(
            timer
                .armed_for
                .is_some_and(|at| at > Instant::now() + Duration::from_secs(4))
        );

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_return_entries_in_order() -> anyhow::Result<()> {
        let mut expected = vec![4u32, 1, 5, 7, 8, 6, 2, 3];

        let actual: Vec<u32> = futures::stream::iter(expected.clone())
            .sequencer(Duration::from_secs(5), 4096)
            .try_collect()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await??;

        expected.sort();
        assert_eq!(expected, actual);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_discard_entries_that_exceeded_the_max_age() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        // `max_item_age` is at least `max_wait`, so frame 2 expires once its gap times out and
        // its own age crosses `max_item_age`.
        let seq_stream =
            seq_stream.sequencer_with_max_age(Duration::from_millis(80), 4096, Some(Duration::from_millis(80)));

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        // Frame 2 arrives first and waits in the buffer for the missing frame 1.
        seq_sink.send(2u32).await?;

        // Drive the sequencer so frame 2 lands in its buffer before sleeping past `max_item_age`.
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(20))
                .await
                .is_err(),
            "nothing is emitted while frame 1 is missing"
        );

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        assert!(
            matches!(seq_stream.try_next().await, Err(DiscardedFrames { first: 1, last: 1 })),
            "missing frame 1 times out first"
        );
        assert!(
            matches!(seq_stream.try_next().await, Err(DiscardedFrames { first: 2, last: 2 })),
            "the stale buffered frame must be discarded, not delivered late"
        );

        seq_sink.send(3u32).await?;
        assert_eq!(Some(3), seq_stream.try_next().await?, "a fresh frame is delivered");

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_preserve_buffered_entries_when_gap_closes_within_max_wait() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        // `max_item_age` (50 ms) is shorter than `max_wait` (2 s); clamping keeps frame 2 alive
        // when frame 1 arrives within `max_wait` (#8832).
        let seq_stream =
            seq_stream.sequencer_with_max_age(Duration::from_secs(2), 4096, Some(Duration::from_millis(50)));

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        seq_sink.send(2u32).await?;
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(20))
                .await
                .is_err(),
            "nothing is emitted while frame 1 is missing"
        );

        tokio::time::sleep(std::time::Duration::from_millis(125)).await;
        seq_sink.send(1u32).await?;
        seq_sink.send(3u32).await?;

        assert_eq!(Some(1), seq_stream.try_next().await?);
        assert_eq!(
            Some(2),
            seq_stream.try_next().await?,
            "frame 2 must be preserved when the gap closes before max_wait"
        );
        assert_eq!(Some(3), seq_stream.try_next().await?);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_preserve_terminating_frame_and_strip_stale_payload() -> anyhow::Result<()> {
        use crate::protocol::Frame;

        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();
        let seq_stream =
            seq_stream.sequencer_with_max_age(Duration::from_millis(80), 4096, Some(Duration::from_millis(50)));

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        seq_sink
            .send(OrderedFrame(Frame {
                frame_id: 2,
                data: b"stale".to_vec().into_boxed_slice(),
                is_terminating: true,
            }))
            .await?;
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(20))
                .await
                .is_err()
        );

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 1, last: 1 })
        ));
        let term = seq_stream
            .try_next()
            .await?
            .expect("terminating marker must be emitted");
        assert_eq!(term.0.frame_id, 2);
        assert!(term.0.is_terminating);
        assert!(
            term.0.data.is_empty(),
            "stale payload on terminating frame must be stripped"
        );

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_enforce_max_age_when_draining_on_close() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();
        let seq_stream =
            seq_stream.sequencer_with_max_age(Duration::from_millis(400), 4096, Some(Duration::from_millis(400)));

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        // Buffer frame 2 behind missing frame 1.
        seq_sink.send(2u32).await?;
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(20))
                .await
                .is_err()
        );

        // Wait half the max age, then drive frame 3 into the buffer while frame 2 is still
        // within `max_wait` so the gap has not timed out yet.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        seq_sink.send(3u32).await?;
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(20))
                .await
                .is_err()
        );

        // Wait until frame 2 has exceeded 400 ms while frame 3 is still fresh (~200 ms), then
        // close the empty channel so the very next poll enters `State::Done` directly.
        tokio::time::sleep(std::time::Duration::from_millis(220)).await;
        seq_sink.close().await?;

        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 1, last: 1 })
        ));
        assert!(
            matches!(seq_stream.try_next().await, Err(DiscardedFrames { first: 2, last: 2 })),
            "expired buffered frame must be discarded during State::Done drain"
        );
        assert_eq!(
            Some(3),
            seq_stream.try_next().await?,
            "fresh buffered frame must still be delivered during State::Done drain"
        );
        assert_eq!(None, seq_stream.try_next().await?);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_deliver_entries_within_the_max_age() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        let seq_stream =
            seq_stream.sequencer_with_max_age(Duration::from_secs(30), 4096, Some(Duration::from_secs(30)));

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        // Same out-of-order arrival and the same buffering delay, but comfortably inside the
        // bound: nothing is dropped.
        seq_sink.send(2u32).await?;
        assert!(
            seq_stream
                .try_next()
                .timeout(futures_time::time::Duration::from_millis(50))
                .await
                .is_err()
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        seq_sink.send(1u32).await?;

        assert_eq!(Some(1), seq_stream.try_next().await?);
        assert_eq!(Some(2), seq_stream.try_next().await?);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_not_allow_emitted_entries() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        let seq_stream = seq_stream.sequencer(Duration::from_secs(1), 4096);

        pin_mut!(seq_sink);
        pin_mut!(seq_stream);

        seq_sink.send(1u32).await?;
        assert_eq!(Some(1), seq_stream.try_next().await?);

        seq_sink.send(2u32).await?;
        assert_eq!(Some(2), seq_stream.try_next().await?);

        seq_sink.send(2u32).await?;
        seq_sink.send(1u32).await?;

        seq_sink.send(3u32).await?;
        assert_eq!(Some(3), seq_stream.try_next().await?);

        Ok(())
    }

    /// Frames waiting behind a gap must not be held for `max_wait`.
    ///
    /// This is the head-of-line stall, measured on a live cluster: with `max_wait` at 3 s a
    /// session returning 98.5 % of its bytes over the wire delivered 0.60 % of them to the
    /// application, and the application-side inter-arrival median sat exactly on the timeout. On a
    /// session with no retransmission the missing frame is never coming, so every second of that
    /// wait is spent on an outcome that cannot change while the frames already received are held.
    #[test_log::test(tokio::test)]
    async fn sequencer_should_abandon_a_gap_once_enough_later_frames_are_waiting() -> anyhow::Result<()> {
        // Far longer than the test should take, so any reliance on the timer trips the bound below
        // rather than becoming a matter of tuning margins.
        let max_wait = Duration::from_secs(5);
        let (mut seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        // Frame 1 never arrives.
        for v in [2u32, 3, 4] {
            seq_sink.feed(v).await?;
        }
        seq_sink.flush().await?;

        let seq_stream = seq_stream.sequencer_with(SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: Some(2),
            adapt_to_reordering: false,
            stream_base: None,
        });
        pin_mut!(seq_stream);

        // The bound is the assertion: without the rule the sequencer holds everything for the full
        // `max_wait`, so a regression trips the timeout instead of blocking the suite for 5 s.
        let released: Vec<u32> = tokio::time::timeout(max_wait / 2, async {
            assert!(
                matches!(seq_stream.try_next().await, Err(DiscardedFrames { first: 1, last: 1 })),
                "the gap must be reported as loss, the signal the consumer already handles"
            );
            seq_stream.by_ref().take(3).try_collect().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("frames already received waited on a frame that is never coming"))??;

        assert_eq!(vec![2, 3, 4], released, "everything behind the gap must follow it out");

        // Held open deliberately: closing the sink would drain the buffer through `State::Done`,
        // which has its own emit path and would pass this test without the rule under test.
        drop(seq_sink);
        Ok(())
    }

    /// Under real loss the frames between the gap and the newest arrival mostly never complete, so
    /// they never reach the sequencer at all and the buffer stays nearly empty. A rule counting
    /// buffered frames then never fires and the timeout takes over — which is exactly what a
    /// cluster showed: at an identical setting the scenario delivered 95–97 % on some runs and
    /// 0.5 % on others, the failing ones with an application-side inter-arrival median sitting
    /// back on the 3 s timeout.
    ///
    /// What is available regardless is how far the sequence has advanced past the gap. One frame
    /// arriving at id 40 says as much about frame 1 as forty buffered frames would.
    #[test_log::test(tokio::test)]
    async fn sequencer_should_abandon_a_gap_when_the_sequence_has_advanced_past_it() -> anyhow::Result<()> {
        let max_wait = Duration::from_secs(5);
        let (mut seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        // Frame 1 is missing and frames 2..=39 never completed, so only one frame is buffered --
        // far below any count-based threshold, yet the sequence has clearly moved on.
        seq_sink.feed(40u32).await?;
        seq_sink.flush().await?;

        let seq_stream = seq_stream.sequencer_with(SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: Some(4),
            adapt_to_reordering: false,
            stream_base: None,
        });
        pin_mut!(seq_stream);

        // Only the frames that the sequence has genuinely left behind. The last `n - 1` before the
        // newest arrival are still inside the reordering window -- the sequence has not advanced
        // far enough past *them* to call them lost -- so they keep the timeout, which is the
        // conservative half of the same rule.
        let now = Instant::now();
        assert!(
            matches!(seq_stream.try_next().await, Err(DiscardedFrames { first: 1, last: 36 })),
            "frames 1..=36 are behind the advanced sequence and must be given up on, in one step"
        );
        assert!(
            now.elapsed() < max_wait / 2,
            "a single frame far ahead is evidence enough, with no frames buffered behind the gap to count; took {:?}",
            now.elapsed()
        );

        drop(seq_sink);
        Ok(())
    }

    /// The inverse, so the rule cannot become "never wait". Below the threshold the sequencer must
    /// still hold the gap open — one frame arriving ahead is ordinary reordering across paths of
    /// differing latency, not a loss.
    #[test_log::test(tokio::test)]
    async fn sequencer_should_keep_waiting_while_fewer_frames_are_behind_the_gap() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(300);
        let (mut seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        // Frame 1 is missing and only one frame is waiting behind it, under the threshold of 3.
        seq_sink.feed(2u32).await?;
        seq_sink.flush().await?;

        let seq_stream = seq_stream.sequencer_with(SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: Some(3),
            adapt_to_reordering: false,
            stream_base: None,
        });
        pin_mut!(seq_stream);

        let now = Instant::now();
        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 1, last: 1 })
        ));
        assert!(
            now.elapsed() >= max_wait,
            "under the threshold the timeout still governs; took {:?}",
            now.elapsed()
        );

        drop(seq_sink);
        Ok(())
    }

    /// A session that *can* recover a missing frame must be unaffected: `None` keeps the timeout
    /// as the only rule, however much piles up behind the gap.
    #[test_log::test(tokio::test)]
    async fn sequencer_without_the_gap_bound_should_still_wait_for_the_timeout() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(300);
        let (mut seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        for v in [2u32, 3, 4, 5, 6] {
            seq_sink.feed(v).await?;
        }
        seq_sink.flush().await?;

        let seq_stream = seq_stream.sequencer_with(SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: None,
            adapt_to_reordering: false,
            stream_base: None,
        });
        pin_mut!(seq_stream);

        let now = Instant::now();
        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 1, last: 1 })
        ));
        assert!(
            now.elapsed() >= max_wait,
            "with no gap bound the timeout is the only rule; took {:?}",
            now.elapsed()
        );

        drop(seq_sink);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_discard_entry_on_timeout() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(25);
        let (mut seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        let input = vec![2u32, 1, 4, 5, 8, 7, 9, 11, 10];

        let input_clone = input.clone();
        let jh = hopr_utils::runtime::prelude::spawn(async move {
            for v in input_clone {
                seq_sink
                    .feed(v)
                    .delay(futures_time::time::Duration::from_millis(5))
                    .await?;
            }
            seq_sink.flush().await?;
            seq_sink.close().await
        });

        let seq_stream = seq_stream.sequencer(timeout, 4096);

        pin_mut!(seq_stream);

        assert_eq!(Some(1), seq_stream.try_next().await?);
        assert_eq!(Some(2), seq_stream.try_next().await?);

        let now = Instant::now();
        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 3, last: 3 })
        ));
        assert!(now.elapsed() >= timeout);

        assert_eq!(Some(4), seq_stream.try_next().await?);
        assert_eq!(Some(5), seq_stream.try_next().await?);

        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 6, last: 6 })
        ));

        assert_eq!(Some(7), seq_stream.try_next().await?);
        assert_eq!(Some(8), seq_stream.try_next().await?);
        assert_eq!(Some(9), seq_stream.try_next().await?);
        assert_eq!(Some(10), seq_stream.try_next().await?);
        assert_eq!(Some(11), seq_stream.try_next().await?);

        assert_eq!(None, seq_stream.try_next().await?);

        let _ = jh.await?;
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_discard_entry_close() -> anyhow::Result<()> {
        let (seq_sink, seq_stream) = futures::channel::mpsc::unbounded();

        let input = vec![2u32, 1, 3, 5, 4, 8, 11];

        hopr_utils::runtime::prelude::spawn(futures::stream::iter(input.clone()).map(Ok).forward(seq_sink)).await??;

        let seq_stream = seq_stream.sequencer(Duration::from_millis(25), 4096);

        pin_mut!(seq_stream);

        assert_eq!(Some(1), seq_stream.try_next().await?);
        assert_eq!(Some(2), seq_stream.try_next().await?);
        assert_eq!(Some(3), seq_stream.try_next().await?);
        assert_eq!(Some(4), seq_stream.try_next().await?);
        assert_eq!(Some(5), seq_stream.try_next().await?);
        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 6, last: 7 })
        ));
        assert_eq!(Some(8), seq_stream.try_next().await?);
        assert!(matches!(
            seq_stream.try_next().await,
            Err(DiscardedFrames { first: 9, last: 10 })
        ));
        assert_eq!(Some(11), seq_stream.try_next().await?);
        assert_eq!(None, seq_stream.try_next().await?);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_discard_entry_when_inner_stream_pending() -> anyhow::Result<()> {
        let sent = vec![4u32, 1, 7, 8, 6, 2, 3];
        let (tx, rx) = futures::channel::mpsc::unbounded();

        pin_mut!(tx);
        tx.send_all(&mut futures::stream::iter(sent.clone()).map(Ok)).await?;

        let rx = rx.sequencer(Duration::from_millis(10), 4096);
        pin_mut!(rx);

        assert!(matches!(rx.next().await, Some(Ok(1))));
        assert!(matches!(rx.next().await, Some(Ok(2))));
        assert!(matches!(rx.next().await, Some(Ok(3))));
        assert!(matches!(rx.next().await, Some(Ok(4))));
        assert!(matches!(
            rx.next().await,
            Some(Err(DiscardedFrames { first: 5, last: 5 }))
        ));
        assert!(matches!(rx.next().await, Some(Ok(6))));
        assert!(matches!(rx.next().await, Some(Ok(7))));
        assert!(matches!(rx.next().await, Some(Ok(8))));

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_discard_entry_when_capacity_is_reached() -> anyhow::Result<()> {
        let sent = vec![4u32, 5, 7, 8, 2, 6, 3];
        let (tx, rx) = futures::channel::mpsc::unbounded();

        pin_mut!(tx);
        tx.send_all(&mut futures::stream::iter(sent.clone()).map(Ok)).await?;

        let rx = rx.sequencer(Duration::from_millis(10), 4);
        pin_mut!(rx);

        assert!(matches!(
            rx.next().await,
            Some(Err(DiscardedFrames { first: 1, last: 3 }))
        ));
        assert!(matches!(rx.next().await, Some(Ok(4))));
        assert!(matches!(rx.next().await, Some(Ok(5))));
        assert!(matches!(rx.next().await, Some(Ok(6))));
        assert!(matches!(rx.next().await, Some(Ok(7))));
        assert!(matches!(rx.next().await, Some(Ok(8))));

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_drain_contiguous_gap_within_single_timeout_window() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(50);
        let (tx, rx) = futures::channel::mpsc::unbounded();

        pin_mut!(tx);
        tx.send_all(&mut futures::stream::iter([1u32, 2, 10, 11, 12]).map(Ok))
            .await?;

        let rx = rx.sequencer(timeout, 4096);
        pin_mut!(rx);

        assert_eq!(Some(1), rx.try_next().await?);
        assert_eq!(Some(2), rx.try_next().await?);

        let now = Instant::now();
        assert!(matches!(
            rx.next().await,
            Some(Err(DiscardedFrames { first: 3, last: 9 }))
        ));
        assert_eq!(Some(10), rx.try_next().await?);
        assert_eq!(Some(11), rx.try_next().await?);
        assert_eq!(Some(12), rx.try_next().await?);

        // The 7-frame gap must be flushed after one timeout window,
        // not at a rate of one frame per window.
        assert!(
            now.elapsed() < 3 * timeout,
            "gap drain took {:?}, expected well under {:?}",
            now.elapsed(),
            7 * timeout
        );

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_drain_interleaved_gaps_within_single_timeout_window() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(50);
        let (tx, rx) = futures::channel::mpsc::unbounded();

        pin_mut!(tx);
        tx.send_all(&mut futures::stream::iter([1u32, 3, 5, 7, 9, 11]).map(Ok))
            .await?;

        let rx = rx.sequencer(timeout, 4096);
        pin_mut!(rx);

        assert_eq!(Some(1), rx.try_next().await?);

        let now = Instant::now();
        for frame in [3u32, 5, 7, 9, 11] {
            assert!(matches!(
                rx.next().await,
                Some(Err(DiscardedFrames { first, last })) if first == frame - 1 && last == frame - 1
            ));
            assert_eq!(Some(frame), rx.try_next().await?);
        }

        assert!(
            now.elapsed() < 2 * timeout,
            "interleaved gaps took {:?} to drain, expected about one {:?} window",
            now.elapsed(),
            timeout
        );

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_should_not_discard_gap_filled_within_timeout() -> anyhow::Result<()> {
        let timeout = Duration::from_millis(100);
        let (tx, rx) = futures::channel::mpsc::unbounded();

        let rx = rx.sequencer(timeout, 4096);
        pin_mut!(tx);
        pin_mut!(rx);

        tx.send(1u32).await?;
        tx.send(3u32).await?;
        assert_eq!(Some(1), rx.try_next().await?);
        // Frame 3 is only buffered, and its wait started, once the sequencer is polled again.
        assert!(futures::poll!(rx.next()).is_pending());

        tokio::time::sleep(timeout / 2).await;
        tx.send(2u32).await?;
        assert_eq!(Some(2), rx.try_next().await?);
        assert_eq!(Some(3), rx.try_next().await?);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_must_terminate_on_last_frame_id() -> anyhow::Result<()> {
        let (tx, rx) = futures::channel::mpsc::unbounded();

        pin_mut!(tx);
        tx.send_all(&mut futures::stream::iter([FrameId::MAX - 1, FrameId::MAX, 1, 2]).map(Ok))
            .await?;

        let mut rx = rx.sequencer(Duration::from_millis(10), 1024);
        rx.next_id = FrameId::MAX - 1;
        pin_mut!(rx);

        const LAST_ID: FrameId = FrameId::MAX - 1;
        assert!(matches!(rx.next().await, Some(Ok(LAST_ID))));
        assert!(matches!(rx.next().await, Some(Ok(FrameId::MAX))));
        assert!(rx.next().await.is_none());

        Ok(())
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn sequencer_must_not_discard_frames_when_buffer_was_empty_after_timeout() -> anyhow::Result<()> {
        let (tx, rx) = futures::channel::mpsc::unbounded();

        let jh = tokio::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            pin_mut!(tx);
            tx.send_all(&mut futures::stream::iter([3, 1, 2, 4]).map(Ok)).await?;

            tokio::time::sleep(Duration::from_millis(150)).await;

            tx.send_all(&mut futures::stream::iter([6, 5, 7]).map(Ok)).await?;

            anyhow::Ok(())
        });

        let chunks = rx
            .sequencer(Duration::from_millis(50), 1024)
            .try_ready_chunks(10)
            .try_collect::<Vec<Vec<_>>>()
            .await?;

        assert_eq!(chunks, vec![vec![1, 2, 3, 4], vec![5, 6, 7]]);
        jh.await??;

        Ok(())
    }

    fn adaptive(max_wait: Duration) -> SequencerConfig {
        SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: None,
            adapt_to_reordering: true,
            stream_base: None,
        }
    }

    /// Feeds `late` after `early`, `apart` apart, as two frames that swapped places on the way.
    async fn reorder<S>(
        sink: &mut futures::channel::mpsc::UnboundedSender<u32>,
        seq: &mut std::pin::Pin<&mut S>,
        early: u32,
        late: u32,
        apart: Duration,
    ) -> anyhow::Result<()>
    where
        S: futures::Stream<Item = Result<u32, DiscardedFrames>>,
    {
        sink.unbounded_send(early)?;
        // The sequencer buffers `early` here and holds it behind the gap.
        assert!(
            tokio::time::timeout(apart, seq.next()).await.is_err(),
            "{early} must wait for {late}"
        );
        sink.unbounded_send(late)?;
        assert_eq!(Some(late), seq.next().await.transpose()?);
        assert_eq!(Some(early), seq.next().await.transpose()?);
        Ok(())
    }

    /// How long the sequencer takes to give up on `missing` once `behind` is waiting.
    async fn time_to_abandon<S>(
        sink: &mut futures::channel::mpsc::UnboundedSender<u32>,
        seq: &mut std::pin::Pin<&mut S>,
        missing: u32,
        behind: u32,
    ) -> anyhow::Result<Duration>
    where
        S: futures::Stream<Item = Result<u32, DiscardedFrames>>,
    {
        sink.unbounded_send(behind)?;
        let start = Instant::now();
        assert!(
            matches!(seq.next().await, Some(Err(DiscardedFrames { first, last })) if first == missing && last == missing)
        );
        let took = start.elapsed();
        assert_eq!(Some(behind), seq.next().await.transpose()?);
        Ok(took)
    }

    /// Before any reordering is seen there is nothing to size the wait by, so a gap waits all of
    /// `max_wait`, as without the adaptation.
    #[test_log::test(tokio::test)]
    async fn an_adaptive_gap_wait_should_be_max_wait_before_any_reordering() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(600);
        let (mut sink, stream) = futures::channel::mpsc::unbounded();
        let seq = stream.sequencer_with(adaptive(max_wait));
        pin_mut!(seq);

        let took = time_to_abandon(&mut sink, &mut seq, 1, 2).await?;
        assert!(took >= max_wait - Duration::from_millis(20), "{took:?}");
        Ok(())
    }

    /// Frames that came 100 ms out of order: the next gap is given up after the 250 ms floor
    /// rather than the 5 s `max_wait`.
    #[test_log::test(tokio::test)]
    async fn an_adaptive_gap_wait_should_follow_the_reordering_seen() -> anyhow::Result<()> {
        let max_wait = Duration::from_secs(5);
        let (mut sink, stream) = futures::channel::mpsc::unbounded();
        let seq = stream.sequencer_sharing(adaptive(max_wait), Some(SharedReorder::warmed()));
        pin_mut!(seq);

        reorder(&mut sink, &mut seq, 2, 1, Duration::from_millis(100)).await?;
        let took = time_to_abandon(&mut sink, &mut seq, 3, 4).await?;
        assert!(
            took >= ReorderConfig::default().floor - Duration::from_millis(20),
            "{took:?}"
        );
        assert!(took < Duration::from_secs(1), "{took:?}");
        Ok(())
    }

    /// Twice the deepest reordering, above the floor: 400 ms apart, an 800 ms wait.
    #[test_log::test(tokio::test)]
    async fn an_adaptive_gap_wait_should_be_twice_the_deepest_reordering() -> anyhow::Result<()> {
        let max_wait = Duration::from_secs(5);
        let (mut sink, stream) = futures::channel::mpsc::unbounded();
        let window = SharedReorder::warmed();
        window.record(Instant::now(), Duration::from_millis(400));
        let seq = stream.sequencer_sharing(adaptive(max_wait), Some(window));
        pin_mut!(seq);

        let took = time_to_abandon(&mut sink, &mut seq, 1, 2).await?;
        assert!(took >= Duration::from_millis(780), "{took:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");
        Ok(())
    }

    /// A frame that comes after its gap was given up is reordering the wait did not cover: it is
    /// dropped as before, and the wait grows to cover it.
    #[test_log::test(tokio::test)]
    async fn a_frame_after_its_abandoned_gap_should_lengthen_the_wait() -> anyhow::Result<()> {
        let max_wait = Duration::from_secs(5);
        let (mut sink, stream) = futures::channel::mpsc::unbounded();
        let seq = stream.sequencer_sharing(adaptive(max_wait), Some(SharedReorder::warmed()));
        pin_mut!(seq);

        reorder(&mut sink, &mut seq, 2, 1, Duration::from_millis(100)).await?;
        // Frame 3 is given up after the floor ...
        let took = time_to_abandon(&mut sink, &mut seq, 3, 4).await?;
        assert!(took < Duration::from_secs(1), "{took:?}");
        // ... and turns up 600 ms after frame 4 began waiting: dropped, but remembered.
        tokio::time::sleep(Duration::from_millis(600).saturating_sub(took)).await;
        sink.unbounded_send(3)?;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), seq.next())
                .await
                .is_err(),
            "a late frame is not emitted"
        );

        let took = time_to_abandon(&mut sink, &mut seq, 5, 6).await?;
        assert!(took >= Duration::from_millis(1150), "{took:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");
        Ok(())
    }

    /// The frame id a successor stream may start at, as far from the start as an id can reasonably be.
    const FAR: FrameId = 1 << 31;

    /// What the sequencer yields until it delivers a frame, within `budget` items: the runs it gave up
    /// on, then the frame, if it got to one.
    async fn runs_until_a_frame<S>(
        seq: &mut std::pin::Pin<&mut S>,
        budget: usize,
    ) -> anyhow::Result<(Vec<DiscardedFrames>, Option<u32>)>
    where
        S: futures::Stream<Item = Result<u32, DiscardedFrames>>,
    {
        let mut runs = Vec::new();
        for _ in 0..budget {
            match seq.next().await {
                Some(Err(run)) => runs.push(run),
                Some(Ok(frame)) => return Ok((runs, Some(frame))),
                None => break,
            }
        }
        Ok((runs, None))
    }

    /// One frame far ahead of the one due next used to cost an item for every id in between, which for
    /// a frame at 2^31 kept the receiver busy for minutes. The item budget is the assertion: giving up
    /// one id per item runs out of it long before the far frame.
    ///
    /// With a gap bound, the sequence has clearly moved past the gap, so all but the last 255 ids before
    /// the far frame are given up at once. Those 255 are still inside the reordering window, and are
    /// given up once the gap wait has run out.
    #[test_log::test(tokio::test)]
    async fn a_frame_far_ahead_should_be_reached_in_two_runs_with_a_gap_bound() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(200);
        let (sink, stream) = futures::channel::mpsc::unbounded();
        let seq = stream.sequencer_with(SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: Some(256),
            adapt_to_reordering: true,
            stream_base: None,
        });
        pin_mut!(seq);

        sink.unbounded_send(1u32)?;
        assert_eq!(Some(1), seq.next().await.transpose()?);

        sink.unbounded_send(FAR)?;
        let start = Instant::now();
        let (runs, frame) = runs_until_a_frame(&mut seq, 8).await?;

        assert_eq!(
            vec![
                DiscardedFrames {
                    first: 2,
                    last: FAR - 256
                },
                DiscardedFrames {
                    first: FAR - 255,
                    last: FAR - 1
                },
            ],
            runs
        );
        assert_eq!(Some(FAR), frame);
        assert!(start.elapsed() >= max_wait, "the last 255 ids wait for the timeout");
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        Ok(())
    }

    /// A closed stream drains what is buffered through its own path, which gives a gap up at once.
    #[test_log::test(tokio::test)]
    async fn a_frame_far_ahead_should_be_reached_in_one_run_when_the_stream_is_done() -> anyhow::Result<()> {
        // Long enough that the timeout cannot be what gives the gap up. The stream is always ready, so
        // the item budget is what bounds a walk that gives the gap up one id at a time.
        let items: Vec<Result<u32, DiscardedFrames>> = futures::stream::iter([1u32, FAR])
            .sequencer(Duration::from_secs(30), 4096)
            .take(8)
            .collect::<Vec<_>>()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await?;

        assert_eq!(
            vec![
                Ok(1),
                Err(DiscardedFrames {
                    first: 2,
                    last: FAR - 1
                }),
                Ok(FAR),
            ],
            items
        );
        Ok(())
    }

    /// Without a gap bound, only the timeout gives a gap up, and it gives all of it up as one run.
    ///
    /// The abandoned gaps are remembered to tell a frame that comes after its gap was given up. Only the
    /// latest are kept however long the run, so a run is remembered by its last ids, as it would be had
    /// it been given up one id at a time.
    #[test_log::test(tokio::test)]
    async fn a_long_run_should_be_one_item_and_be_remembered_by_its_latest_ids_only() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(100);
        let (sink, stream) = futures::channel::mpsc::unbounded();
        let window = SharedReorder::default();
        let seq = stream.sequencer_sharing(adaptive(max_wait), Some(window.clone()));
        pin_mut!(seq);

        sink.unbounded_send(1u32)?;
        assert_eq!(Some(1), seq.next().await.transpose()?);
        sink.unbounded_send(FAR)?;
        let start = Instant::now();
        let (runs, frame) = runs_until_a_frame(&mut seq, 8).await?;
        assert_eq!(
            vec![DiscardedFrames {
                first: 2,
                last: FAR - 1
            }],
            runs
        );
        assert_eq!(Some(FAR), frame);
        assert!(start.elapsed() >= max_wait, "only the timeout gives the gap up");
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());

        let now = Instant::now();
        let last = FAR - 1;
        let oldest_remembered = last - (ABANDONED_MEMORY as FrameId - 1);
        for id in oldest_remembered..=last {
            assert!(
                window.late(id, now).is_some_and(|late| late >= max_wait),
                "frame {id} was given up behind a frame that had waited the gap wait out"
            );
        }
        for id in [2, oldest_remembered - 1] {
            assert_eq!(None, window.late(id, now), "frame {id} is no longer remembered");
        }
        Ok(())
    }

    /// A run shorter than the memory is remembered whole.
    #[test_log::test(tokio::test)]
    async fn a_short_run_should_be_remembered_whole() -> anyhow::Result<()> {
        let max_wait = Duration::from_millis(100);
        let (sink, stream) = futures::channel::mpsc::unbounded();
        let window = SharedReorder::default();
        let seq = stream.sequencer_sharing(adaptive(max_wait), Some(window.clone()));
        pin_mut!(seq);

        sink.unbounded_send(1u32)?;
        assert_eq!(Some(1), seq.next().await.transpose()?);
        sink.unbounded_send(11)?;
        let (runs, frame) = runs_until_a_frame(&mut seq, 8).await?;
        assert_eq!(vec![DiscardedFrames { first: 2, last: 10 }], runs);
        assert_eq!(Some(11), frame);

        let now = Instant::now();
        for id in 2..=10 {
            assert!(window.late(id, now).is_some(), "frame {id} was given up");
        }
        for id in [1, 11] {
            assert_eq!(None, window.late(id, now), "frame {id} was delivered");
        }
        Ok(())
    }

    /// A copy of a frame that was already emitted can sit at the head of the buffer, because it arrived
    /// before the frame was emitted. It cannot be emitted, and must not hold up the frames behind it.
    #[test_log::test(tokio::test)]
    async fn a_copy_of_an_emitted_frame_should_not_hold_the_frames_behind_it() -> anyhow::Result<()> {
        let (sink, stream) = futures::channel::mpsc::unbounded();
        let seq = stream.sequencer(Duration::from_millis(50), 4096);
        pin_mut!(seq);

        for frame in [3u32, 3, 1, 2] {
            sink.unbounded_send(frame)?;
        }
        for expected in [1u32, 2, 3] {
            assert_eq!(Some(expected), seq.next().await.transpose()?);
        }

        sink.unbounded_send(4)?;
        let next = tokio::time::timeout(Duration::from_secs(2), seq.next())
            .await
            .map_err(|_| anyhow::anyhow!("a frame waited behind a copy of an emitted frame"))?;
        assert_eq!(Some(4), next.transpose()?);
        Ok(())
    }

    /// Giving up on a gap in one step must end where giving up one id at a time did, judging the evidence
    /// as it is at one instant: the walk ran until a rule stopped holding or the frame buffered was reached.
    #[test]
    fn giving_up_a_gap_in_one_step_should_end_where_giving_up_one_id_at_a_time_did() {
        /// The walk the sequencer did before: one id per step, each judged on its own.
        fn walked(
            next_id: FrameId,
            head: FrameId,
            timed_out: bool,
            buffered: usize,
            capacity: usize,
            n: Option<usize>,
        ) -> FrameId {
            let gives_up = |id: FrameId| {
                timed_out
                    || buffered == capacity
                    || n.is_some_and(|n| buffered >= n || head > id.saturating_add(n as FrameId - 1))
            };
            (next_id..head).find(|id| !gives_up(*id)).unwrap_or(head)
        }

        let starts = (1..=10).chain(FrameId::MAX - 20..=FrameId::MAX - 1);
        for next_id in starts {
            for head in next_id + 1..=next_id.saturating_add(20) {
                for (buffered, capacity) in [(1, 8), (3, 8), (8, 8)] {
                    for timed_out in [false, true] {
                        for n in [None, Some(1), Some(2), Some(4), Some(16), Some(100)] {
                            let ended_at = walked(next_id, head, timed_out, buffered, capacity, n);
                            let expected = (ended_at > next_id).then_some(ended_at);
                            assert_eq!(
                                expected,
                                give_up_at(next_id, head, timed_out, buffered, capacity, n),
                                "next {next_id}, head {head}, timed out {timed_out}, {buffered}/{capacity} buffered, \
                                 bound {n:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn based(base: FrameId, max_wait: Duration) -> SequencerConfig {
        SequencerConfig {
            max_wait,
            capacity: 4096,
            max_item_age: None,
            max_frames_behind_gap: Some(256),
            adapt_to_reordering: false,
            stream_base: Some(base),
        }
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_with_a_stream_base_should_start_there_and_drop_everything_below() -> anyhow::Result<()> {
        // Predecessor frames (900 and 6 are the reviewer's) before, between and after the new ones.
        let out: Vec<u32> = futures::stream::iter(vec![900, 6, 1000, 999, 1002, 1, 1001, 5, 1003])
            .sequencer_with(based(1000, Duration::from_secs(30)))
            .try_collect()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await??;
        assert_eq!(vec![1000, 1001, 1002, 1003], out);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_with_a_stream_base_should_not_let_a_predecessor_frame_discard_the_new_stream()
    -> anyhow::Result<()> {
        // Old frame 900 first, then 899 new frames: nothing may be reported discarded.
        let frames: Vec<u32> = std::iter::once(900).chain(1000..1900).collect();
        let out: Vec<Result<u32, DiscardedFrames>> = futures::stream::iter(frames)
            .sequencer_with(based(1000, Duration::from_secs(30)))
            .collect()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await?;
        assert_eq!(
            (1000..1900).collect::<Vec<_>>(),
            out.into_iter().collect::<Result<Vec<_>, _>>()?
        );
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_with_a_stream_base_should_give_up_a_missing_first_frame_by_the_gap_rule() -> anyhow::Result<()> {
        let mut cfg = based(50, Duration::from_secs(30));
        cfg.max_frames_behind_gap = Some(2);
        // The input stays open (the sender lives to the end of the test), so neither the end of the stream nor
        // the 30 s wait can give frame 50 up within the deadline: only the gap rule can.
        let (tx, rx) = futures::channel::mpsc::unbounded();
        for frame in [49, 51, 52, 53, 54] {
            tx.unbounded_send(frame)?;
        }
        let out: Vec<Result<u32, DiscardedFrames>> = rx
            .sequencer_with(cfg)
            .take(5)
            .collect()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await?;
        assert_eq!(Err(DiscardedFrames { first: 50, last: 50 }), out[0], "{out:?}");
        let delivered: Vec<u32> = out.into_iter().filter_map(Result::ok).collect();
        assert_eq!(vec![51, 52, 53, 54], delivered);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn sequencer_with_the_highest_stream_base_should_not_end_the_sequence() -> anyhow::Result<()> {
        let base = crate::MAX_STREAM_BASE;
        let out: Vec<u32> = futures::stream::iter(vec![base + 1, base - 1, base, base + 2])
            .sequencer_with(based(base, Duration::from_secs(30)))
            .try_collect()
            .timeout(futures_time::time::Duration::from_secs(5))
            .await??;
        assert_eq!(vec![base, base + 1, base + 2], out);
        Ok(())
    }
}
