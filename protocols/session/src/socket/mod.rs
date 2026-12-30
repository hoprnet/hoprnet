//! This module defines the socket-like interface for Session protocol.

pub mod ack_state;
mod loss_report;
pub mod loss_signal;
pub mod state;

/// Contains socket statistics types.
#[cfg(feature = "telemetry")]
pub mod telemetry;

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::{FutureExt, SinkExt, StreamExt, TryStreamExt, future, future::AbortHandle};
use loss_report::{FRAME_LOSS_REPORT_INTERVAL, FrameLossReport};
use loss_signal::FrameLossSignal;
use state::{SocketComponents, SocketState, Stateless};
use tracing::{Instrument, instrument::WithSubscriber};
#[cfg(feature = "telemetry")]
use {
    strum::IntoDiscriminant,
    telemetry::{SessionMessageDiscriminants, SessionTelemetryTracker},
};

use crate::{
    MAX_SESSION_MTU,
    errors::SessionError,
    processing::{ReassemblerExt, ReorderConfig, SegmenterExt, SequencerExt, types::FrameInspector},
    protocol::{
        FrameId, OrderedFrame, Segment, SegmentRequest, SeqIndicator, SessionCodec, SessionMessage,
        stop_on_invalid_header,
    },
    session_frame_size,
};

/// Configuration object for [`SessionSocket`].
#[derive(Debug, Copy, Clone, Eq, PartialEq, smart_default::SmartDefault)]
pub struct SessionSocketConfig {
    /// The maximum size of a frame on the read/write interface of the [`SessionSocket`].
    ///
    /// Clamped by [`session_frame_size`] between one [`crate::session_socket_mtu`] payload and:
    /// - `SeqIndicator::MAX` + 1 segments for stateless sockets, or
    /// - min(`SeqIndicator::MAX` + 1, `SegmentRequest::MAX_MISSING_SEGMENTS_PER_FRAME`) segments for stateful sockets
    ///
    /// Default is [`MAX_SESSION_MTU`], i.e. exactly one segment per frame.
    #[default(MAX_SESSION_MTU)]
    pub frame_size: usize,
    /// The maximum time to wait for a frame to be fully received.
    ///
    /// Default is 800 ms.
    #[default(Duration::from_millis(800))]
    pub frame_timeout: Duration,
    /// Maximum number of segments to buffer in the downstream transport.
    /// If 0 is given, the transport is unbuffered.
    ///
    /// Default is 0.
    #[default(0)]
    pub max_buffered_segments: usize,
    /// Capacity of the frame reconstructor, the maximum number of incomplete frames, before
    /// they are dropped.
    ///
    /// Default is 8192.
    #[default(8192)]
    pub capacity: usize,
    /// Flushes data written to the socket immediately to the underlying transport.
    ///
    /// Default is false.
    #[default(false)]
    pub flush_immediately: bool,
    /// Preserve datagram boundaries: each write to the socket is emitted as exactly one frame and
    /// delivered to the peer as exactly one read, regardless of [`Self::frame_size`]. Use for
    /// datagram-oriented targets (UDP/WireGuard). Only meaningful on stateless sockets.
    ///
    /// Default is false.
    #[default(false)]
    pub datagram: bool,
    /// Capacity of the control channel, the maximum number of outstanding control messages.
    ///
    /// This option affects stateful sockets.
    ///
    /// Default is 2048.
    #[default(2048)]
    pub control_channel_capacity: usize,
    /// Maximum time a fully-received frame may sit in the ordering buffer before being discarded
    /// rather than delivered.
    ///
    /// Bounds how stale delivered data can be, so a stall surfaces as clean loss instead of a burst
    /// of seconds-old frames. Distinct from [`Self::frame_timeout`], which bounds how long a
    /// *missing* frame is waited for. Default `None` (no bound).
    ///
    /// A frame dropped here has already been acknowledged, since the acknowledgement is queued at
    /// reassembly. That is deliberate: the ack states that the *path* delivered the frame, which it
    /// did, and the drop is a local freshness policy applied afterwards. Withholding the ack would
    /// make the sender retransmit data we discarded precisely for being stale, reintroducing the
    /// latency tail this bound exists to remove.
    #[default(None)]
    pub max_frame_age: Option<Duration>,
    /// Abandon the frame due next once this many later frames are already waiting behind it,
    /// instead of holding them for [`Self::frame_timeout`].
    ///
    /// Head-of-line bound. `frame_timeout` waits for a frame that may still arrive; this bounds
    /// how much already-received data is held hostage while that wait runs. On a session without
    /// retransmission the missing frame is never coming, so the wait is pure cost: measured on a
    /// cluster, 98.5% of bytes returned over the wire while 0.60% reached the application and the
    /// application-side inter-arrival median sat exactly on the timeout.
    ///
    /// Counting frames rather than watching a clock decides on evidence -- a queue building up
    /// behind a gap is a lost frame, where one or two frames ahead is ordinary reordering. The
    /// right value tracks reordering depth, which is throughput x latency spread, so it is
    /// deployment-specific and meant to be tuned. `None` (default) keeps the previous behaviour.
    #[default(None)]
    pub max_frames_behind_gap: Option<usize>,
    /// Wait on a missing frame only as long as the reordering the Session has shown supports, as
    /// sized by [`Self::reorder`], at most [`Self::frame_timeout`], and all of it before enough
    /// reordering is seen. Stateless sockets only.
    ///
    /// Head-of-line bound by time where [`Self::max_frames_behind_gap`] bounds by count. The frame
    /// timeout is sized for the worst a deployment may see, and a Session without retransmission
    /// that loses a frame holds everything behind it for that long, waiting for something that is
    /// never coming. Measured on a cluster after a forward relayer died: the Exit's first
    /// complete frames waited the whole 3 s behind frames lost before the path was replaced. A
    /// frame that arrives after its gap was given up lengthens the wait again. A reliable socket
    /// keeps the whole timeout, since a retransmission can still fill the gap.
    ///
    /// Default is true.
    #[default(true)]
    pub adapt_gap_wait: bool,
    /// How [`Self::adapt_gap_wait`] sizes the wait. Validated only when `adapt_gap_wait` is on
    /// ([`SessionError::InvalidConfig`]): `factor >= 1`, `min_samples >= 1` and
    /// `memory >= min_observation`. A `floor` above the frame timeout is capped by it.
    pub reorder: ReorderConfig,
    /// The first frame id of the stream, for a socket that succeeds an earlier stream under the
    /// same pseudonym. `None` (default) starts at 1; otherwise it must lie in
    /// `1..=`[`MAX_STREAM_BASE`], or the socket is not created
    /// ([`SessionError::InvalidConfig`]).
    ///
    /// Frame ids restart at 1 with every socket, so a late frame of the predecessor stream (its
    /// terminating one included) cannot be told from a frame of the successor by its id. With a
    /// base, the successor sends its first frame as `stream_base` and expects the peer's first
    /// frame as `stream_base` too, and the base is chosen above every id the predecessor used.
    /// Each predecessor frame is then below the base, and the socket drops it as an already seen
    /// (old) frame: stateless sockets before reassembly, and the sequencer for anything that
    /// still reaches it. It does not move the expected id, close the stream or count as a loss
    /// (the loss report counts it as a duplicate segment).
    ///
    /// Both peers must use the same value. The Start protocol negotiates it (`SessionResumed`);
    /// a one-sided base leaves the other side waiting for frame 1, or dropping the peer's frames.
    ///
    /// Stateless sockets only: [`SessionSocket::new`] (the acknowledged socket) rejects it, because
    /// retransmission and acknowledgement state has not been verified for a stream that does not
    /// start at 1, and the transport takes over only stateless Sessions.
    #[default(None)]
    pub stream_base: Option<FrameId>,
}

/// The progress of a stateless socket's stream, shared with whoever holds a clone.
///
/// Lets a manager that may replace the socket (see [`SessionSocketConfig::stream_base`]) learn the highest frame id
/// either direction has used, without reading anything from the socket itself. Both counters only ever grow, and
/// read `0` until the first segment.
#[derive(Debug, Clone, Default)]
pub struct StreamProgress {
    received: Arc<AtomicU32>,
    sent: Arc<AtomicU32>,
}

impl StreamProgress {
    /// A progress that starts at the given highest frame ids, as of a stream known up to them.
    pub fn starting_at(highest_received: FrameId, highest_sent: FrameId) -> Self {
        Self {
            received: Arc::new(AtomicU32::new(highest_received)),
            sent: Arc::new(AtomicU32::new(highest_sent)),
        }
    }

    /// The highest frame id of any segment received so far, whether or not its frame was ever completed or
    /// delivered.
    pub fn highest_received(&self) -> FrameId {
        self.received.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The highest frame id of any segment sent so far.
    pub fn highest_sent(&self) -> FrameId {
        self.sent.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How many incoming messages the read path takes between two consumptions of Tokio's cooperative budget.
///
/// A poll then drains at most this many times the 128-unit budget (2048 messages) before yielding,
/// well under a millisecond, while consuming budget on every packet measurably slowed the read path.
const READ_BUDGET_EVERY: u32 = 16;

/// Control messages the egress sends in a row before it serves a ready fresh segment.
///
/// Enough for a retransmission to overtake the fresh backlog, small enough that acknowledgement traffic cannot starve
/// it.
const MAX_CONSECUTIVE_CONTROL: usize = 16;

/// Marks each segment as sent on `state` when the egress takes it. When `segments` ends, it drops `state` and sets
/// `ended`.
///
/// The state holds a control sender, so keeping it past the end of `segments` would keep the egress task alive.
fn segments_sent_on_dequeue<const C: usize, S: SocketState<C> + 'static>(
    mut segments: impl futures::Stream<Item = Segment> + Unpin,
    state: S,
    ended: Arc<AtomicBool>,
) -> impl futures::Stream<Item = SessionMessage<C>> {
    let mut state = Some(state);
    futures::stream::poll_fn(move |cx| {
        let polled = segments.poll_next_unpin(cx);
        match &polled {
            Poll::Ready(Some(segment)) => {
                let _span = tracing::debug_span!("SessionSocket::packets_out::segmenter").entered();
                if let Some(Err(error)) = state.as_mut().map(|st| st.segment_sent(segment)) {
                    tracing::debug!(%error, "outgoing segment state update failed");
                }
            }
            Poll::Ready(None) => {
                drop(state.take());
                ended.store(true, std::sync::atomic::Ordering::Release);
            }
            Poll::Pending => {}
        }
        polled.map(|segment| segment.map(SessionMessage::<C>::Segment))
    })
}

/// Passes items to `inner` and reports through `drained` the first flush of `inner` that completes after
/// `fresh_ended` was set.
///
/// The egress forwards an item only after it has sent the one before, so once the fresh segments have ended, that
/// flush has written all of them to the transport. `SessionSocket::poll_close` waits for it, because the transport
/// can be torn down as soon as the socket is closed. `drain_done` stays set after that flush, so that a write that
/// fails later, such as a control message the stopped state no longer needs, is not taken for a loss of data.
struct DrainSignalSink<Si> {
    inner: Si,
    fresh_ended: Arc<AtomicBool>,
    drained: Option<futures::channel::oneshot::Sender<()>>,
    drain_done: Arc<AtomicBool>,
}

impl<Si> DrainSignalSink<Si> {
    fn signal_if_drained(&mut self) {
        if self.fresh_ended.load(std::sync::atomic::Ordering::Acquire)
            && let Some(drained) = self.drained.take()
        {
            self.drain_done.store(true, std::sync::atomic::Ordering::Release);
            // The socket may be gone already, then nobody waits for the signal.
            let _ = drained.send(());
        }
    }
}

impl<T, Si: futures::Sink<T> + Unpin> futures::Sink<T> for DrainSignalSink<Si> {
    type Error = Si::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // The egress flushes only when its stream has nothing ready, and control messages can stay ready for as
        // long as the peer keeps sending. So once the fresh segments have ended, the next item flushes them here.
        if self.drained.is_some() && self.fresh_ended.load(std::sync::atomic::Ordering::Acquire) {
            futures::ready!(self.inner.poll_flush_unpin(cx))?;
            self.signal_if_drained();
        }
        self.inner.poll_ready_unpin(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        self.inner.start_send_unpin(item)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        futures::ready!(self.inner.poll_flush_unpin(cx))?;
        self.signal_if_drained();
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        futures::ready!(self.inner.poll_close_unpin(cx))?;
        self.signal_if_drained();
        Poll::Ready(Ok(()))
    }
}

/// Merges `control` and `fresh`, serving `control` first but `fresh` at least once per `MAX_CONSECUTIVE_CONTROL + 1`
/// items.
fn control_first<T>(
    control: impl futures::Stream<Item = T> + Unpin,
    fresh: impl futures::Stream<Item = T> + Unpin,
) -> impl futures::Stream<Item = T> {
    futures::stream::select_with_strategy(control, fresh, |served: &mut usize| {
        if *served < MAX_CONSECUTIVE_CONTROL {
            *served += 1;
            futures::stream::PollNext::Left
        } else {
            *served = 0;
            futures::stream::PollNext::Right
        }
    })
}

/// The highest allowed [`SessionSocketConfig::stream_base`], 2^31.
///
/// It leaves half of the `u32` frame id space (2^31 frames) to the stream, which cannot be
/// exhausted in practice, and keeps the sequencer's "frame id 0 ends the sequence" wrap-around
/// far away.
pub const MAX_STREAM_BASE: FrameId = 1 << 31;

/// Validates the configured stream base and returns the first frame id (1 for `None`).
fn first_frame_id(stream_base: Option<FrameId>) -> Result<FrameId, SessionError> {
    match stream_base {
        None => Ok(1),
        Some(base) if (1..=MAX_STREAM_BASE).contains(&base) => Ok(base),
        Some(base) => Err(SessionError::InvalidConfig(format!(
            "stream base {base} is outside of 1..={MAX_STREAM_BASE}"
        ))),
    }
}

/// Validates the gap wait's configuration. A floor above the frame timeout is accepted: the wait is capped by it.
fn validate_reorder(cfg: &ReorderConfig) -> Result<(), SessionError> {
    let invalid = |reason: &str| Err(SessionError::InvalidConfig(format!("reorder config: {reason}")));
    if cfg.factor < 1 {
        return invalid("factor must be at least 1");
    }
    if cfg.min_samples < 1 {
        return invalid("min_samples must be at least 1");
    }
    if cfg.memory < cfg.min_observation {
        return invalid("memory must be at least min_observation");
    }
    Ok(())
}

/// Logs a failed update of the socket state.
///
/// When the Session is closing, frames that are still in the pipeline can no longer update it.
/// It's a normal situation and not an error.
fn log_state_update_error(error: &SessionError, message: &'static str) {
    if matches!(error, SessionError::StateNotRunning) {
        tracing::debug!(%error, message);
    } else {
        tracing::error!(%error, message);
    }
}

enum WriteState {
    WriteOnly,
    Writing,
    Flushing(usize),
}

/// Socket-like object implementing the Session protocol that can operate on any transport that
/// implements [`futures::io::AsyncRead`] and [`futures::io::AsyncWrite`].
///
/// The [`SocketState`] `S` given during instantiation can facilitate reliable or unreliable
/// behavior (see [`AcknowledgementState`](ack_state::AcknowledgementState))
///
/// The constant argument `C` specifies the MTU in bytes of the underlying transport.
#[pin_project::pin_project(PinnedDrop)]
pub struct SessionSocket<const C: usize, S: SocketState<C>> {
    state: S,
    span: tracing::Span,
    // This is where upstream writes the to-be-segmented frame data to
    upstream_frames_in: Pin<Box<dyn futures::io::AsyncWrite + Send>>,
    // This is where upstream reads the reconstructed frame data from
    downstream_frames_out: Pin<Box<dyn futures::io::AsyncRead + Send>>,
    write_state: WriteState,
    // Resolves once the egress task has written every segment of `upstream_frames_in` to the transport.
    // Only a stateful socket has an egress task; a stateless one writes to the transport directly.
    egress_drained: Option<futures::channel::oneshot::Receiver<()>>,
}

// Ensure `state.stop()` runs even if the socket is dropped without
// `poll_close` (e.g. its owning task was aborted). Without this, the
// detached tasks spawned in `SocketState::run` keep their own channel
// senders and never terminate, pinning the FrameInspector, ring-buffer,
// and ack buffers per leaked session.
#[pin_project::pinned_drop]
impl<const C: usize, S: SocketState<C>> PinnedDrop for SessionSocket<C, S> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        let _entered = this.span.enter();
        if let Err(error) = this.state.stop() {
            tracing::debug!(%error, "state.stop on SessionSocket drop failed");
        }
    }
}

impl<const C: usize> SessionSocket<C, Stateless<C>> {
    /// Creates a new stateless socket suitable for fast UDP-like communication.
    ///
    /// Note that this results in a faster socket than if created via [`SessionSocket::new`] with
    /// [`Stateless`]. This is because the frame inspector does not need to be instantiated.
    ///
    /// `loss_signal`, when given, is stamped at every frame the socket loses (a frame that expired
    /// incomplete or a sequencer discard, never a duplicate), for a reader that has to react within
    /// seconds; the per-window log summary is too coarse for that. It also follows every segment and
    /// every reassembled frame, so that it can tell frames that stall before any of them is lost.
    /// `None` records nothing.
    pub fn new_stateless<T, I>(
        id: I,
        transport: T,
        cfg: SessionSocketConfig,
        loss_signal: Option<Arc<FrameLossSignal>>,
        #[cfg(feature = "telemetry")] stats: impl SessionTelemetryTracker + Clone + Send + 'static,
    ) -> Result<Self, SessionError>
    where
        T: futures::io::AsyncRead + futures::io::AsyncWrite + Send + Unpin + 'static,
        I: std::fmt::Display + Clone,
    {
        Self::new_stateless_tracked(
            id,
            transport,
            cfg,
            loss_signal,
            None,
            #[cfg(feature = "telemetry")]
            stats,
        )
    }

    /// Like [`new_stateless`](Self::new_stateless), and additionally publishes the stream's progress in `progress`:
    /// the highest frame id of any segment received, and of any segment sent (see [`StreamProgress`]).
    pub fn new_stateless_tracked<T, I>(
        id: I,
        transport: T,
        cfg: SessionSocketConfig,
        loss_signal: Option<Arc<FrameLossSignal>>,
        progress: Option<StreamProgress>,
        #[cfg(feature = "telemetry")] stats: impl SessionTelemetryTracker + Clone + Send + 'static,
    ) -> Result<Self, SessionError>
    where
        T: futures::io::AsyncRead + futures::io::AsyncWrite + Send + Unpin + 'static,
        I: std::fmt::Display + Clone,
    {
        let progress_out = progress.clone();
        let first_frame_id = first_frame_id(cfg.stream_base)?;
        if cfg.adapt_gap_wait {
            validate_reorder(&cfg.reorder)?;
        }
        let span = tracing::debug_span!("session.socket");
        let _entered = span.enter();
        // Preserve frame boundaries within the number of segments SeqIndicator can enumerate.
        let frame_size = session_frame_size::<C>(cfg.frame_size, (SeqIndicator::MAX + 1) as usize);

        // Segment data incoming/outgoing using underlying transport
        let mut framed = asynchronous_codec::Framed::new(transport, SessionCodec::<C>);

        // Check if we allow sending multiple segments to downstream in a single write
        // The HWM cannot be 0 bytes
        framed.set_send_high_water_mark(1.max(cfg.max_buffered_segments * C));

        // Downstream transport
        let (packets_out, packets_in) = framed.split();
        let packets_in = stop_on_invalid_header(packets_in);

        // If needed, add also stats to individual stages.
        #[cfg(feature = "telemetry")]
        let (s0, s1, s2, s3) = { (stats.clone(), stats.clone(), stats.clone(), stats.clone()) };

        // Pipeline IN: Data incoming from Upstream
        let upstream_frames_in = packets_out
            .with(move |segment: Segment| {
                #[cfg(feature = "telemetry")]
                s0.outgoing_message(SessionMessageDiscriminants::Segment);
                if let Some(progress) = &progress_out {
                    progress
                        .sent
                        .fetch_max(segment.frame_id, std::sync::atomic::Ordering::Relaxed);
                }

                future::ok::<_, SessionError>(SessionMessage::<C>::Segment(segment))
            })
            .segmenter_with_terminating_segment_from::<C>(frame_size, cfg.datagram, first_frame_id);

        // Everything below the first frame id counts as seen, a predecessor stream's frames included
        let last_emitted_frame = Arc::new(AtomicU32::new(first_frame_id - 1));
        let last_emitted_frame_clone = last_emitted_frame.clone();

        // Dropped frames are counted and reported once per window, not logged one by one
        let loss_report = Arc::new(FrameLossReport::with_signal(
            &id,
            FRAME_LOSS_REPORT_INTERVAL,
            loss_signal,
        ));
        let (lr1, lr2, lr3) = (loss_report.clone(), loss_report.clone(), loss_report);

        // The reordering the reassembler and the sequencer both see, which sizes the gap wait.
        let reorder = cfg
            .adapt_gap_wait
            .then(|| crate::processing::SharedReorder::new(cfg.reorder));
        let reorder_s1 = reorder.clone();

        // Debug tracing spans for individual pipeline stages
        let stage1_span = tracing::debug_span!("SessionSocket::packets_in::pre_reassembly");
        let stage2_span = tracing::debug_span!("SessionSocket::packets_in::pre_sequencing");
        let stage3_span = tracing::debug_span!("SessionSocket::packets_in::post_sequencing");

        let (packets_in_abort_handle, packets_in_abort_reg) = AbortHandle::new_pair();

        // Pipeline OUT: Packets incoming from Downstream
        // Continue receiving packets from downstream, unless we received a terminating frame.
        // Once the terminating frame is received, the `packets_in_abort_handle` is triggered, terminating the pipeline.
        let mut budget_tick = 0u32;
        let downstream_frames_out = futures::stream::Abortable::new(packets_in, packets_in_abort_reg)
            // Filter-out segments that we've seen already
            .filter_map(move |packet| {
                let _span = stage1_span.enter();
                let result = match packet {
                    Ok(packet) => {
                        packet.try_as_segment().filter(|s| {
                            #[cfg(feature = "telemetry")]
                            s1.incoming_message(SessionMessageDiscriminants::Segment);

                            if let Some(progress) = &progress {
                                progress
                                    .received
                                    .fetch_max(s.frame_id, std::sync::atomic::Ordering::Relaxed);
                            }
                            // Filter old frame ids to save space in the Reassembler
                            let last_emitted_id = last_emitted_frame.load(std::sync::atomic::Ordering::Relaxed);
                            if s.frame_id <= last_emitted_id {
                                tracing::trace!(frame_id = s.frame_id, last_emitted_id, "frame already seen");
                                // A segment of a frame whose gap was given up: it never completes, so this
                                // is the only place to learn the wait was too short for it.
                                if let Some(reorder) = reorder_s1.as_ref() {
                                    let now = std::time::Instant::now();
                                    if let Some(late) = reorder.late(s.frame_id, now) {
                                        tracing::debug!(
                                            frame_id = s.frame_id,
                                            late_ms = late.as_millis() as u64,
                                            "segment came after its frame's gap was given up"
                                        );
                                        reorder.record(now, late);
                                    }
                                }
                                lr1.duplicate_segment();
                                false
                            } else {
                                lr1.segment_received(s.frame_id);
                                true
                            }
                        })
                    }
                    Err(error) => {
                        if error.is_fatal_header() {
                            tracing::error!(%error, "invalid session header; terminating session reader");
                        } else {
                            tracing::error!(%error, "unparseable packet");
                        }
                        #[cfg(feature = "telemetry")]
                        s1.error();
                        None
                    }
                };
                // The input channel takes no part in Tokio's cooperative budget, so without this a
                // backlog of messages that produce no output would be drained in a single poll.
                budget_tick = budget_tick.wrapping_add(1);
                if budget_tick.is_multiple_of(READ_BUDGET_EVERY) {
                    futures::future::Either::Right(async move {
                        hopr_utils::runtime::prelude::consume_budget().await;
                        result
                    })
                } else {
                    futures::future::Either::Left(futures::future::ready(result))
                }
            })
            // Reassemble the segments into frames
            .reassembler_sharing(cfg.frame_timeout, cfg.capacity, reorder.clone())
            // Discard frames that we could not reassemble
            .filter_map(move |maybe_frame| {
                let _span = stage2_span.enter();
                futures::future::ready(match maybe_frame {
                    Ok(frame) => {
                        lr2.frame_reassembled();
                        #[cfg(feature = "telemetry")]
                        s2.frame_completed();
                        Some(OrderedFrame(frame))
                    }
                    Err(error) => {
                        tracing::debug!(%error, "failed to reassemble frame");
                        lr2.frame_not_reassembled();
                        #[cfg(feature = "telemetry")]
                        s2.incomplete_frame();
                        None
                    }
                })
            })
            // Put the frames into the correct sequence by Frame Ids
            .sequencer_sharing(
                crate::processing::SequencerConfig {
                    max_wait: cfg.frame_timeout,
                    capacity: cfg.capacity,
                    max_item_age: cfg.max_frame_age,
                    max_frames_behind_gap: cfg.max_frames_behind_gap,
                    adapt_to_reordering: cfg.adapt_gap_wait,
                    stream_base: cfg.stream_base,
                },
                reorder,
            )
            // Discard frames missing from the sequence
            .filter_map(move |maybe_frame| {
                let _span = stage3_span.enter();
                future::ready(match maybe_frame {
                    Ok(frame) => {
                        last_emitted_frame_clone.store(frame.0.frame_id, std::sync::atomic::Ordering::Relaxed);
                        if frame.0.is_terminating {
                            tracing::debug!("terminating frame received");
                            packets_in_abort_handle.abort();
                        }
                        lr3.frame_emitted();
                        #[cfg(feature = "telemetry")]
                        s3.frame_emitted();
                        Some(Ok::<_, std::io::Error>(frame.0))
                    }
                    // Downstream skips discarded frames
                    Err(gap) => {
                        tracing::debug!(first = gap.first, last = gap.last, "frames discarded");
                        lr3.frames_discarded(u64::from(gap.count()));
                        #[cfg(feature = "telemetry")]
                        s3.frames_discarded(gap.count());
                        None
                    }
                })
            })
            .into_async_read();

        Ok(Self {
            state: Stateless::new(id),
            span: span.clone(),
            upstream_frames_in: Box::pin(upstream_frames_in),
            downstream_frames_out: Box::pin(downstream_frames_out),
            write_state: if cfg.flush_immediately {
                WriteState::Writing
            } else {
                WriteState::WriteOnly
            },
            egress_drained: None,
        })
    }
}

impl<const C: usize, S: SocketState<C> + Clone + 'static> SessionSocket<C, S> {
    /// Creates a stateful socket with frame inspection capabilities - suitable for communication
    /// requiring TCP-like delivery guarantees.
    ///
    /// `loss_signal`, when given, is stamped at every frame the socket loses (a frame that expired
    /// incomplete or a sequencer discard, never a duplicate), for a reader that has to react within
    /// seconds; the per-window log summary is too coarse for that. It also follows every segment and
    /// every reassembled frame, so that it can tell frames that stall before any of them is lost.
    /// `None` records nothing.
    pub fn new<T>(
        transport: T,
        mut state: S,
        cfg: SessionSocketConfig,
        loss_signal: Option<Arc<FrameLossSignal>>,
        #[cfg(feature = "telemetry")] stats: impl SessionTelemetryTracker + Clone + Send + 'static,
    ) -> Result<Self, SessionError>
    where
        T: futures::io::AsyncRead + futures::io::AsyncWrite + Send + Unpin + 'static,
    {
        if cfg.stream_base.is_some() {
            return Err(SessionError::InvalidConfig(
                "a stream base is supported on stateless sockets only".into(),
            ));
        }
        let span = tracing::debug_span!("session.socket");
        let _entered = span.enter();
        // The upper bound is additionally limited by the missing-segment bitmap in SegmentRequests.
        let frame_size = session_frame_size::<C>(
            cfg.frame_size,
            SegmentRequest::<C>::MAX_MISSING_SEGMENTS_PER_FRAME.min((SeqIndicator::MAX + 1) as usize),
        );

        // Segment data incoming/outgoing using underlying transport
        let mut framed = asynchronous_codec::Framed::new(transport, SessionCodec::<C>);

        // Check if we allow sending multiple segments to downstream in a single write
        // The HWM cannot be 0 bytes
        framed.set_send_high_water_mark(1.max(cfg.max_buffered_segments * C));

        // If needed, add also stats to individual stages.
        #[cfg(feature = "telemetry")]
        let (s0, s1, s2, s3) = { (stats.clone(), stats.clone(), stats.clone(), stats.clone()) };

        // Downstream transport
        let (packets_out, packets_in) = framed.split();
        let packets_in = stop_on_invalid_header(packets_in);

        let inspector = FrameInspector::new(cfg.capacity);

        tracing::debug!(
            capacity = cfg.control_channel_capacity,
            "creating session control channel"
        );
        let (ctl_tx, ctl_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel::<SessionMessage<C>>(
            cfg.control_channel_capacity.max(128),
        );
        state.run(SocketComponents {
            inspector: Some(inspector.clone()),
            ctl_tx,
        })?;

        // Pipeline IN: Data incoming from Upstream
        let (segments_tx, segments_rx) = futures::channel::mpsc::channel::<Segment>(cfg.capacity);
        let upstream_frames_in = segments_tx
            // Datagram mode is stateless-only (see `SessionSocketConfig::datagram`): a stateful
            // socket's NACK missing-segment bitmap addresses only the first 8 segments of a frame,
            // so an oversized datagram frame (9-63 segments) could not be recovered. Force it off
            // here regardless of `cfg`, so the invariant holds even if a caller mis-sets the flag.
            .segmenter_with_terminating_segment::<C>(frame_size, false);

        // A segment counts as sent when it is taken for the transport, not when it is queued, so a frame
        // waiting behind a backlog is not retransmitted before it has even gone out. Raised only for
        // segments from Upstream, not for those from the Control stream (= segment resends).
        let fresh_ended = Arc::new(AtomicBool::new(false));
        let segments_rx = segments_sent_on_dequeue::<C, _>(segments_rx, state.clone(), fresh_ended.clone());
        let (drained_tx, egress_drained) = futures::channel::oneshot::channel();
        let drain_done = Arc::new(AtomicBool::new(false));
        let packets_out = DrainSignalSink {
            inner: packets_out,
            fresh_ended,
            drained: Some(drained_tx),
            drain_done: drain_done.clone(),
        };

        // We have to merge the streams here and spawn a special task for it
        // Since the control messages from the State can come independent of Upstream writes.
        // Control messages go first: behind a backlog of fresh data, a retransmission would reach the
        // peer after its sequencer has given up the gap. Each sent frame is retransmitted a bounded
        // number of times, and after `MAX_CONSECUTIVE_CONTROL` control messages a ready fresh segment is
        // served, so neither a retransmission storm nor acknowledgement traffic can starve fresh data.
        hopr_utils::runtime::prelude::spawn(
            control_first(ctl_rx, segments_rx)
                .map(move |msg| {
                    #[cfg(feature = "telemetry")]
                    s0.outgoing_message(msg.discriminant());
                    Ok(msg)
                })
                .forward(packets_out)
                .map(move |result| match result {
                    Ok(_) => tracing::debug!("outgoing packet processing done"),
                    // Every segment written to the socket has reached the transport, and the owner of the
                    // transport may tear it down from then on. What fails now is control traffic for a state
                    // that is stopping, so nothing written to the socket is lost.
                    Err(error) if drain_done.load(std::sync::atomic::Ordering::Acquire) => {
                        tracing::debug!(%error, "outgoing packet processing ended after the socket was drained")
                    }
                    Err(error) => {
                        tracing::error!(%error, "error while processing outgoing packets")
                    }
                })
                .instrument(tracing::debug_span!("SessionSocket::packets_out"))
                .with_current_subscriber(),
        );

        let last_emitted_frame = Arc::new(AtomicU32::new(0));
        let last_emitted_frame_clone = last_emitted_frame.clone();

        let (packets_in_abort_handle, packets_in_abort_reg) = AbortHandle::new_pair();

        // Dropped frames are counted and reported once per window, not logged one by one
        let loss_report = Arc::new(FrameLossReport::with_signal(
            state.session_id(),
            FRAME_LOSS_REPORT_INTERVAL,
            loss_signal,
        ));
        let (lr1, lr2, lr3) = (loss_report.clone(), loss_report.clone(), loss_report);

        // Pipeline OUT: Packets incoming from Downstream
        let mut st_1 = state.clone();
        let mut st_2 = state.clone();
        let mut st_3 = state.clone();

        // Continue receiving packets from downstream, unless we received a terminating frame.
        // Once the terminating frame is received, the `packets_in_abort_handle` is triggered, terminating the pipeline.
        let mut budget_tick = 0u32;
        let downstream_frames_out = futures::stream::Abortable::new(packets_in, packets_in_abort_reg)
            // Filter out Session control messages and update the State, pass only Segments onwards
            .filter_map(move |packet| {
                let _span = tracing::debug_span!("SessionSocket::packets_in::pre_reassembly").entered();
                let result = match packet {
                    Ok(packet) => {
                        if let Err(error) = st_1.incoming_message(&packet) {
                            tracing::debug!(%error, "incoming message state update failed");
                        }
                        #[cfg(feature = "telemetry")]
                        s1.incoming_message(packet.discriminant());

                        // Filter old frame ids to save space in the Reassembler
                        packet.try_as_segment().filter(|s| {
                            let last_emitted_id = last_emitted_frame.load(std::sync::atomic::Ordering::Relaxed);
                            if s.frame_id <= last_emitted_id {
                                tracing::trace!(frame_id = s.frame_id, last_emitted_id, "frame already seen");
                                lr1.duplicate_segment();
                                false
                            } else {
                                lr1.segment_received(s.frame_id);
                                true
                            }
                        })
                    }
                    Err(error) => {
                        if error.is_fatal_header() {
                            tracing::error!(%error, "invalid session header; terminating session reader");
                        } else {
                            tracing::error!(%error, "unparseable packet");
                        }
                        #[cfg(feature = "telemetry")]
                        s1.error();
                        None
                    }
                };
                // The input channel takes no part in Tokio's cooperative budget, so without this a
                // backlog of messages that produce no output would be drained in a single poll.
                budget_tick = budget_tick.wrapping_add(1);
                if budget_tick.is_multiple_of(READ_BUDGET_EVERY) {
                    futures::future::Either::Right(async move {
                        hopr_utils::runtime::prelude::consume_budget().await;
                        result
                    })
                } else {
                    futures::future::Either::Left(futures::future::ready(result))
                }
            })
            // Reassemble segments into frames
            .reassembler_with_inspector(cfg.frame_timeout, cfg.capacity, inspector)
            // Notify State once a frame has been reassembled, discard frames that we could not reassemble
            .filter_map(move |maybe_frame| {
                let _span = tracing::debug_span!("SessionSocket::packets_in::pre_sequencing").entered();
                futures::future::ready(match maybe_frame {
                    Ok(frame) => {
                        lr2.frame_reassembled();
                        if let Err(error) = st_2.frame_complete(frame.frame_id) {
                            log_state_update_error(&error, "frame complete state update failed");
                        }
                        #[cfg(feature = "telemetry")]
                        s2.frame_completed();
                        Some(OrderedFrame(frame))
                    }
                    Err(error) => {
                        tracing::debug!(%error, "failed to reassemble frame");
                        lr2.frame_not_reassembled();
                        #[cfg(feature = "telemetry")]
                        s2.incomplete_frame();
                        None
                    }
                })
            })
            // Put the frames into the correct sequence by Frame Ids
            .sequencer_with(crate::processing::SequencerConfig {
                max_wait: cfg.frame_timeout,
                capacity: cfg.capacity,
                max_item_age: cfg.max_frame_age,
                max_frames_behind_gap: cfg.max_frames_behind_gap,
                // A retransmission can still fill the gap, so it is waited out in full.
                adapt_to_reordering: false,
                stream_base: None,
            })
            // Discard frames missing from the sequence and
            // notify the State about emitted or discarded frames
            .filter_map(move |maybe_frame| {
                let _span = tracing::debug_span!("SessionSocket::packets_in::post_sequencing").entered();
                // Filter out discarded Frames and dispatch events to the State if needed
                future::ready(match maybe_frame {
                    Ok(frame) => {
                        if let Err(error) = st_3.frame_emitted(frame.0.frame_id) {
                            log_state_update_error(&error, "frame received state update failed");
                        }
                        last_emitted_frame_clone.store(frame.0.frame_id, std::sync::atomic::Ordering::Relaxed);
                        if frame.0.is_terminating {
                            tracing::debug!("terminating frame received");
                            packets_in_abort_handle.abort();
                        }
                        lr3.frame_emitted();
                        #[cfg(feature = "telemetry")]
                        s3.frame_emitted();
                        Some(Ok::<_, std::io::Error>(frame.0))
                    }
                    Err(gap) => {
                        tracing::debug!(first = gap.first, last = gap.last, "frames discarded");
                        lr3.frames_discarded(u64::from(gap.count()));
                        if let Err(error) = st_3.frames_discarded(gap.first, gap.last) {
                            log_state_update_error(&error, "frame discarded state update failed");
                        }
                        #[cfg(feature = "telemetry")]
                        s3.frames_discarded(gap.count());
                        None // Downstream skips discarded frames
                    }
                })
            })
            .into_async_read();

        Ok(Self {
            state,
            span: span.clone(),
            upstream_frames_in: Box::pin(upstream_frames_in),
            downstream_frames_out: Box::pin(downstream_frames_out),
            write_state: if cfg.flush_immediately {
                WriteState::Writing
            } else {
                WriteState::WriteOnly
            },
            egress_drained: Some(egress_drained),
        })
    }
}

impl<const C: usize, S: SocketState<C> + Clone + 'static> futures::io::AsyncRead for SessionSocket<C, S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("SessionSocket::poll_read", len = buf.len()).entered();
        this.downstream_frames_out.as_mut().poll_read(cx, buf)
    }
}

impl<const C: usize, S: SocketState<C> + Clone + 'static> futures::io::AsyncWrite for SessionSocket<C, S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("SessionSocket::poll_write", len = buf.len()).entered();
        loop {
            match this.write_state {
                WriteState::WriteOnly => {
                    return this.upstream_frames_in.as_mut().poll_write(cx, buf);
                }
                WriteState::Writing => {
                    let len = futures::ready!(this.upstream_frames_in.as_mut().poll_write(cx, buf))?;
                    *this.write_state = WriteState::Flushing(len);
                }
                WriteState::Flushing(len) => {
                    let res = futures::ready!(this.upstream_frames_in.as_mut().poll_flush(cx)).map(|_| *len);
                    *this.write_state = WriteState::Writing;
                    return Poll::Ready(res);
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("SessionSocket::poll_flush").entered();
        this.upstream_frames_in.as_mut().poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("SessionSocket::poll_close").entered();
        // Queues the terminating segment and ends the segments to send. Safe to poll again once done.
        if let Err(error) = futures::ready!(this.upstream_frames_in.as_mut().poll_close(cx)) {
            // Nothing more can be sent, so there is nothing to wait for.
            if let Err(error) = this.state.stop() {
                tracing::debug!(%error, "state.stop on SessionSocket close failed");
            }
            return Poll::Ready(Err(error));
        }

        // The owner of the transport may tear it down once this returns, so the queued segments, the
        // terminating one included, must be written to it first. The state keeps running meanwhile, so the
        // frames sent in the meantime can still be retransmitted.
        if let Some(drained) = this.egress_drained.as_mut() {
            if futures::ready!(drained.poll_unpin(cx)).is_err() {
                // The egress task has logged why it ended.
                tracing::debug!("the egress ended before it wrote every queued segment");
            }
            *this.egress_drained = None;
        }

        if let Err(error) = this.state.stop() {
            tracing::debug!(%error, "state.stop on SessionSocket close failed");
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "runtime-tokio")]
impl<const C: usize, S: SocketState<C> + Clone + 'static> tokio::io::AsyncRead for SessionSocket<C, S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let slice = buf.initialize_unfilled();
        let n = std::task::ready!(futures::AsyncRead::poll_read(self.as_mut(), cx, slice))?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "runtime-tokio")]
impl<const C: usize, S: SocketState<C> + Clone + 'static> tokio::io::AsyncWrite for SessionSocket<C, S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, std::io::Error>> {
        futures::AsyncWrite::poll_write(self.as_mut(), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        futures::AsyncWrite::poll_flush(self.as_mut(), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        futures::AsyncWrite::poll_close(self.as_mut(), cx)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use futures::{AsyncReadExt, AsyncWriteExt};
    use futures_time::future::FutureExt;
    use hopr_crypto_packet::prelude::HoprPacket;

    use super::*;
    #[cfg(feature = "telemetry")]
    use crate::socket::telemetry::{NoopTracker, tests::TestTelemetryTracker};
    use crate::{AcknowledgementState, AcknowledgementStateConfig, utils::test::*};

    const MTU: usize = HoprPacket::PAYLOAD_SIZE;

    /// The frame size production actually feeds a Session: [`MAX_SESSION_MTU`].
    ///
    /// `MTU` here is the real HOPR packet payload, so this is exactly one segment per frame and is
    /// therefore also the real frame boundary — which is what the expectations below are about (how
    /// much a lost frame costs).
    const FRAME_SIZE: usize = MAX_SESSION_MTU;

    const DATA_SIZE: usize = 17 * MTU + 271; // Use some size not directly divisible by the MTU

    #[test]
    fn state_update_errors_are_debug_only_when_the_session_is_closing() {
        use test_log::tracing_subscriber::{Layer, layer::SubscriberExt};

        struct LogLevels(std::sync::Arc<parking_lot::Mutex<Vec<tracing::Level>>>);

        impl<S: tracing::Subscriber> Layer<S> for LogLevels {
            fn on_event(&self, event: &tracing::Event<'_>, _: test_log::tracing_subscriber::layer::Context<'_, S>) {
                self.0.lock().push(*event.metadata().level());
            }
        }

        let levels = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let subscriber = test_log::tracing_subscriber::registry().with(LogLevels(levels.clone()));
        tracing::subscriber::with_default(subscriber, || {
            log_state_update_error(&SessionError::StateNotRunning, "frame complete state update failed");
            log_state_update_error(&SessionError::InvalidFrameId, "frame complete state update failed");
        });
        assert_eq!(*levels.lock(), vec![tracing::Level::DEBUG, tracing::Level::ERROR]);
    }

    /// Always-ready transport: reads come from a fixed buffer, writes go nowhere.
    struct ReadyTransport(futures::io::Cursor<Vec<u8>>);

    impl futures::io::AsyncRead for ReadyTransport {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl futures::io::AsyncWrite for ReadyTransport {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A backlog of messages that produce no output must not hold the reading task: a timer on a
    /// current-thread runtime has to keep firing while `read` drains it.
    #[tokio::test(flavor = "current_thread")]
    async fn read_of_a_backlog_without_output_should_yield_to_the_scheduler() -> anyhow::Result<()> {
        use crate::protocol::{Segment, SeqIndicator};

        const BACKLOG: usize = 600_000;

        let acknowledgement = Vec::from(SessionMessage::<MTU>::Acknowledge(vec![1].try_into()?));
        let expected = b"after the backlog";
        let segment = Vec::from(SessionMessage::<MTU>::Segment(Segment {
            frame_id: 1,
            seq_idx: 0,
            seq_flags: SeqIndicator::new_with_flags(1, false),
            data: expected.to_vec().into_boxed_slice(),
        }));
        let mut input = Vec::with_capacity(BACKLOG * acknowledgement.len() + segment.len());
        for _ in 0..BACKLOG {
            input.extend_from_slice(&acknowledgement);
        }
        input.extend_from_slice(&segment);

        for stateless in [true, false] {
            let transport = ReadyTransport(futures::io::Cursor::new(input.clone()));
            let mut socket = if stateless {
                SessionSocket::new_stateless(
                    "backlog",
                    transport,
                    SessionSocketConfig::default(),
                    None,
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            } else {
                SessionSocket::new(
                    transport,
                    Stateless::<MTU>::new("backlog"),
                    SessionSocketConfig::default(),
                    None,
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            };

            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ticks = std::sync::Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
            let ticker = tokio::spawn({
                let (stop, ticks) = (stop.clone(), ticks.clone());
                async move {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        ticks.lock().expect("ticks lock").push(std::time::Instant::now());
                    }
                }
            });
            // Let the ticker start before the read begins.
            tokio::time::sleep(Duration::from_millis(5)).await;

            let started = std::time::Instant::now();
            let mut output = [0u8; 64];
            let read = tokio::time::timeout(Duration::from_secs(60), socket.read(&mut output)).await??;
            let ended = std::time::Instant::now();
            let drain_time = ended - started;
            assert_eq!(&output[..read], expected);

            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            ticker.await?;
            // The longest stretch of the read without a timer tick: the gaps between ticks, clipped to the
            // read. A read that never yields leaves one gap as long as the whole drain.
            let mut points = vec![started];
            points.extend(
                ticks
                    .lock()
                    .expect("ticks lock")
                    .iter()
                    .copied()
                    .filter(|tick| *tick > started && *tick < ended),
            );
            points.push(ended);
            let worst = points
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .max()
                .unwrap_or_default();

            assert!(
                drain_time > Duration::from_millis(20),
                "backlog drained too fast ({drain_time:?}) for the check to be meaningful"
            );
            assert!(
                worst * 4 < drain_time,
                "stateless={stateless}: timer was starved for {worst:?} while read drained for {drain_time:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn malformed_messages_should_close_only_when_the_boundary_is_unknown() -> anyhow::Result<()> {
        use tokio_util::compat::TokioAsyncReadCompatExt;

        use crate::protocol::{Segment, SeqIndicator};

        let acknowledgement = Vec::from(SessionMessage::<MTU>::Acknowledge(vec![1].try_into()?));
        let expected = b"next valid segment";
        let segment = Vec::from(SessionMessage::<MTU>::Segment(Segment {
            frame_id: 1,
            seq_idx: 0,
            seq_flags: SeqIndicator::new_with_flags(1, false),
            data: expected.to_vec().into_boxed_slice(),
        }));
        for stateless in [false, true] {
            for (prefix, terminal) in [
                (vec![0xee], true),
                (vec![SessionMessage::<MTU>::VERSION, 0, 0xff, 0xff], true),
                (vec![SessionMessage::<MTU>::VERSION, 0xff, 0, 2, 0xaa, 0xbb], false),
                (vec![SessionMessage::<MTU>::VERSION, 0, 0, 1, 0xaa], false),
            ] {
                let (transport, mut remote) = tokio::io::duplex(8192);
                let mut socket = if stateless {
                    SessionSocket::new_stateless(
                        "malformed",
                        transport.compat(),
                        SessionSocketConfig::default(),
                        None,
                        #[cfg(feature = "telemetry")]
                        NoopTracker,
                    )?
                } else {
                    SessionSocket::new(
                        transport.compat(),
                        Stateless::<MTU>::new("malformed"),
                        SessionSocketConfig::default(),
                        None,
                        #[cfg(feature = "telemetry")]
                        NoopTracker,
                    )?
                };
                let mut data = prefix;
                data.extend_from_slice(&acknowledgement);
                data.extend_from_slice(&segment);
                tokio::io::AsyncWriteExt::write_all(&mut remote, &data).await?;
                let mut output = [0; 64];
                let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut output)).await??;
                if terminal {
                    assert_eq!(read, 0, "fatal header must terminate the session read direction");
                    assert_eq!(socket.read(&mut output).await?, 0, "termination is permanent");
                } else {
                    assert_eq!(
                        &output[..read],
                        expected,
                        "a known boundary must preserve the next message"
                    );
                }
                // Keep `remote` alive until after the reads: transport EOF must not be required.
                drop(remote);
            }
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn closing_the_socket_should_drain_outgoing_segments_and_close_the_transport() -> anyhow::Result<()> {
        use crate::protocol::{Segment, SeqIndicator};

        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);
        let mut socket = SessionSocket::new(
            alice,
            Stateless::<MTU>::new("alice"),
            SessionSocketConfig::default(),
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let expected = b"queued before closing";
        socket.write_all(expected).await?;
        socket.flush().await?;
        socket.close().await?;

        // Wait for transport EOF, not just the terminating segment: the detached outgoing
        // task must finish forwarding and close its sink before this test's runtime exits.
        let messages =
            futures::TryStreamExt::try_collect::<Vec<_>>(asynchronous_codec::FramedRead::new(bob, SessionCodec::<MTU>))
                .timeout(futures_time::time::Duration::from_secs(5))
                .await??;
        assert_eq!(
            messages,
            vec![
                SessionMessage::Segment(Segment {
                    frame_id: 1,
                    seq_idx: 0,
                    seq_flags: SeqIndicator::new_with_flags(1, false),
                    data: expected.to_vec().into_boxed_slice(),
                }),
                SessionMessage::Segment(Segment::terminating(2)),
            ],
            "all queued data must precede the terminating segment, with no control messages"
        );
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn session_socket_should_preserve_datagram_frame_size() -> anyhow::Result<()> {
        for (frame_size, datagram_size) in [
            (SessionSocketConfig::default().frame_size, 1452),
            (1456, 1456),
            (1500, 1500),
            (2800, 2800),
        ] {
            let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);
            let cfg = SessionSocketConfig {
                frame_size,
                ..Default::default()
            };
            let mut sender = SessionSocket::<MTU, _>::new_stateless(
                "alice",
                alice,
                cfg,
                None,
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?;
            let mut receiver = SessionSocket::<MTU, _>::new_stateless(
                "bob",
                bob,
                cfg,
                None,
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?;
            let data = vec![7u8; datagram_size];
            sender.write_all(&data).await?;
            sender.flush().await?;

            // UDP forwarding turns each read into a datagram: read_exact would hide a split frame.
            let mut received = vec![0u8; datagram_size + 1];
            let n = receiver
                .read(&mut received)
                .timeout(futures_time::time::Duration::from_secs(2))
                .await??;
            assert_eq!(n, datagram_size, "frame_size={frame_size}");
            assert_eq!(&received[..n], data);
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_unidirectional_should_work() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        #[cfg(feature = "telemetry")]
        let (alice_tracker, bob_tracker) = (TestTelemetryTracker::default(), TestTelemetryTracker::default());

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            alice_tracker.clone(),
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            bob_tracker.clone(),
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();

        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let mut bob_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(data, bob_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        #[cfg(feature = "telemetry")]
        {
            insta::assert_yaml_snapshot!(alice_tracker);
            insta::assert_yaml_snapshot!(bob_tracker);
        }

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateful_socket_unidirectional_should_work() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(2),
            acknowledgement_delay: Duration::from_millis(5),
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();

        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let mut bob_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(data, bob_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_bidirectional_should_work() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        #[cfg(feature = "telemetry")]
        let (alice_tracker, bob_tracker) = (TestTelemetryTracker::default(), TestTelemetryTracker::default());

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            alice_tracker.clone(),
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            bob_tracker.clone(),
        )?;

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&alice_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        bob_socket
            .write_all(&bob_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        bob_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(alice_sent_data, bob_recv_data);

        let mut alice_recv_data = [0u8; DATA_SIZE];
        alice_socket
            .read_exact(&mut alice_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(bob_sent_data, alice_recv_data);

        #[cfg(feature = "telemetry")]
        {
            insta::assert_yaml_snapshot!(alice_tracker);
            insta::assert_yaml_snapshot!(bob_tracker);
        }

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateful_socket_bidirectional_should_work() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);

        // use hopr_network_types::capture::PcapIoExt;
        // let (alice, bob) = (alice.capture("alice.pcap"), bob.capture("bob.pcap"));

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(2),
            acknowledgement_delay: Duration::from_millis(10),
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&alice_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        bob_socket
            .write_all(&bob_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        bob_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(alice_sent_data, bob_recv_data);

        let mut alice_recv_data = [0u8; DATA_SIZE];
        alice_socket
            .read_exact(&mut alice_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(bob_sent_data, alice_recv_data);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_unidirectional_should_work_with_mixing() -> anyhow::Result<()> {
        let network_cfg = FaultyNetworkConfig {
            mixing_factor: 10,
            ..Default::default()
        };

        let (alice, bob) = setup_alice_bob::<MTU>(network_cfg, None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(data, bob_recv_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateful_socket_unidirectional_should_work_with_mixing() -> anyhow::Result<()> {
        let network_cfg = FaultyNetworkConfig {
            mixing_factor: 10,
            ..Default::default()
        };

        let (alice, bob) = setup_alice_bob::<MTU>(network_cfg, None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(2),
            acknowledgement_delay: Duration::from_millis(5),
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(data, bob_recv_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_bidirectional_should_work_with_mixing() -> anyhow::Result<()> {
        let network_cfg = FaultyNetworkConfig {
            mixing_factor: 10,
            ..Default::default()
        };

        let (alice, bob) = setup_alice_bob::<MTU>(network_cfg, None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&alice_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        bob_socket
            .write_all(&bob_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        bob_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(alice_sent_data, bob_recv_data);

        let mut alice_recv_data = [0u8; DATA_SIZE];
        alice_socket
            .read_exact(&mut alice_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(bob_sent_data, alice_recv_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateful_socket_bidirectional_should_work_with_mixing() -> anyhow::Result<()> {
        let network_cfg = FaultyNetworkConfig {
            mixing_factor: 10,
            ..Default::default()
        };

        let (alice, bob) = setup_alice_bob::<MTU>(network_cfg, None, None);

        let sock_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(2),
            acknowledgement_delay: Duration::from_millis(5),
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            sock_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&alice_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        bob_socket
            .write_all(&bob_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        bob_socket.flush().await?;

        let mut bob_recv_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(alice_sent_data, bob_recv_data);

        let mut alice_recv_data = [0u8; DATA_SIZE];
        alice_socket
            .read_exact(&mut alice_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        assert_eq!(bob_sent_data, alice_recv_data);

        alice_socket.close().await?;
        bob_socket.close().await?;

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_unidirectional_should_should_skip_missing_frames() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(
            FaultyNetworkConfig {
                avg_delay: Duration::from_millis(10),
                ids_to_drop: HashSet::from_iter([0_usize]),
                ..Default::default()
            },
            None,
            None,
        );

        let alice_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let bob_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(55),
            ..Default::default()
        };

        #[cfg(feature = "telemetry")]
        let (alice_tracker, bob_tracker) = (TestTelemetryTracker::default(), TestTelemetryTracker::default());

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            alice_cfg,
            None,
            #[cfg(feature = "telemetry")]
            alice_tracker.clone(),
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            bob_cfg,
            None,
            #[cfg(feature = "telemetry")]
            bob_tracker.clone(),
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;
        alice_socket.close().await?;

        let mut bob_data = Vec::with_capacity(DATA_SIZE);
        bob_socket
            .read_to_end(&mut bob_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;

        // The whole first frame is discarded due to the missing first segment. A frame is a whole
        // number of segments, so the data lost is exactly the frame size.
        let segment_payload = FRAME_SIZE;
        assert_eq!(data.len() - segment_payload, bob_data.len());
        assert_eq!(&data[segment_payload..], &bob_data);

        bob_socket.close().await?;

        #[cfg(feature = "telemetry")]
        {
            insta::assert_yaml_snapshot!(alice_tracker);
            insta::assert_yaml_snapshot!(bob_tracker);
        }

        Ok(())
    }

    /// A sequencer discard is recorded into the loss signal, on both socket kinds.
    ///
    /// The network drops the one segment of frame 1, so that frame never arrives at all and the
    /// sequencer gives up on the gap once later frames have arrived behind it (`max_frames_behind_gap`).
    /// That is the discard event. Both kinds run with a state that does not retransmit (`Stateless`),
    /// so the lost frame is not recovered and there is no retransmitted duplicate here; the duplicate
    /// case has its own test, which feeds one in directly.
    #[test_log::test(tokio::test)]
    async fn a_sequencer_discard_is_recorded_by_both_socket_kinds() -> anyhow::Result<()> {
        for stateless in [true, false] {
            let (alice, bob) = setup_alice_bob::<MTU>(
                FaultyNetworkConfig {
                    avg_delay: Duration::from_millis(10),
                    ids_to_drop: HashSet::from_iter([0_usize]),
                    ..Default::default()
                },
                None,
                None,
            );

            let signal = Arc::new(FrameLossSignal::new());
            let bob_cfg = SessionSocketConfig {
                frame_size: FRAME_SIZE,
                frame_timeout: Duration::from_millis(300),
                max_frames_behind_gap: Some(1),
                ..Default::default()
            };
            let alice_cfg = SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            };

            let mut alice_socket = if stateless {
                SessionSocket::<MTU, _>::new_stateless(
                    "alice",
                    alice,
                    alice_cfg,
                    None,
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            } else {
                SessionSocket::<MTU, _>::new(
                    alice,
                    Stateless::<MTU>::new("alice"),
                    alice_cfg,
                    None,
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            };
            let mut bob_socket = if stateless {
                SessionSocket::<MTU, _>::new_stateless(
                    "bob",
                    bob,
                    bob_cfg,
                    Some(signal.clone()),
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            } else {
                SessionSocket::<MTU, _>::new(
                    bob,
                    Stateless::<MTU>::new("bob"),
                    bob_cfg,
                    Some(signal.clone()),
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?
            };

            assert_eq!(0, signal.lost_total(), "nothing was lost before a frame went out");

            let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
            alice_socket
                .write_all(&data)
                .timeout(futures_time::time::Duration::from_secs(2))
                .await??;
            alice_socket.flush().await?;

            // Everything except the lost first frame.
            let mut received = vec![0u8; DATA_SIZE - FRAME_SIZE];
            bob_socket
                .read_exact(&mut received)
                .timeout(futures_time::time::Duration::from_secs(20))
                .await??;
            assert_eq!(&data[FRAME_SIZE..], &received, "stateless={stateless}");

            assert!(
                signal.lost_within(Duration::from_secs(30)),
                "the discarded frame must be recorded as recent loss (stateless={stateless})"
            );
            assert_eq!(
                1,
                signal.lost_total(),
                "one discarded frame is one loss (stateless={stateless})"
            );

            alice_socket.close().await?;
            bob_socket.close().await?;
        }
        Ok(())
    }

    /// One raw segment message, as it arrives off the wire.
    fn raw_segment(frame_id: u32, seq_idx: u8, segments: u8, data: &[u8]) -> Vec<u8> {
        use crate::protocol::{Segment, SeqIndicator};

        Vec::from(SessionMessage::<MTU>::Segment(Segment {
            frame_id,
            seq_idx,
            seq_flags: SeqIndicator::new_with_flags(segments, false),
            data: data.to_vec().into_boxed_slice(),
        }))
    }

    /// Opens the receive side of either socket kind over an in-memory transport, recording into `signal`.
    ///
    /// `reliable` is the real [`ReliableSocket`](crate::ReliableSocket) with an [`AcknowledgementState`], which
    /// requests the missing segments of an incomplete frame, not the stateless one.
    fn open_raw_receiver(
        reliable: bool,
        frame_timeout: Duration,
        signal: &Arc<FrameLossSignal>,
    ) -> anyhow::Result<(Box<dyn futures::io::AsyncRead + Send + Unpin>, tokio::io::DuplexStream)> {
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (transport, remote) = tokio::io::duplex(1 << 20);
        let cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout,
            ..Default::default()
        };
        let socket: Box<dyn futures::io::AsyncRead + Send + Unpin> = if reliable {
            Box::new(SessionSocket::<MTU, _>::new(
                transport.compat(),
                AcknowledgementState::<MTU>::new("bob", AcknowledgementStateConfig::default()),
                cfg,
                Some(signal.clone()),
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?)
        } else {
            Box::new(SessionSocket::<MTU, _>::new_stateless(
                "bob",
                transport.compat(),
                cfg,
                Some(signal.clone()),
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?)
        };
        Ok((socket, remote))
    }

    /// A frame that expires incomplete is recorded, on the stateless and on the reliable socket alike.
    ///
    /// Only the first of the frame's two segments ever arrives, so the reassembler gives up on the
    /// frame when its timeout runs out. The reliable socket asks for the missing segment meanwhile (into
    /// the transport nobody reads), which does not change that it is lost.
    #[test_log::test(tokio::test)]
    async fn a_frame_that_expires_incomplete_is_recorded_by_both_socket_kinds() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        for reliable in [false, true] {
            let signal = Arc::new(FrameLossSignal::new());
            let (mut socket, mut remote) = open_raw_receiver(reliable, Duration::from_millis(100), &signal)?;
            assert_eq!(0, signal.lost_total(), "nothing lost yet (reliable={reliable})");

            remote.write_all(&raw_segment(1, 0, 2, b"first half")).await?;

            // Nothing is ever delivered; the read only gives the reassembler time to expire the frame.
            let mut buf = [0u8; 64];
            let _ = tokio::time::timeout(Duration::from_millis(800), socket.read(&mut buf)).await;

            assert!(
                signal.lost_within(Duration::from_secs(30)),
                "the incomplete frame must be recorded as recent loss (reliable={reliable})"
            );
            assert_eq!(
                1,
                signal.lost_total(),
                "one incomplete frame is one loss (reliable={reliable})"
            );
        }
        Ok(())
    }

    /// A duplicate segment is delivery, not loss, on both socket kinds.
    ///
    /// Frame 1 is delivered whole and read, which makes it the last emitted frame; its segment then
    /// arrives a second time, which is the duplicate the socket filters as already seen, and frame 2
    /// behind it still comes through. Nothing was lost, so the signal stays empty.
    #[test_log::test(tokio::test)]
    async fn a_duplicate_segment_is_not_recorded_by_either_socket_kind() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        for reliable in [false, true] {
            let signal = Arc::new(FrameLossSignal::new());
            let (mut socket, mut remote) = open_raw_receiver(reliable, Duration::from_millis(100), &signal)?;

            let first = raw_segment(1, 0, 1, b"frame one");
            remote.write_all(&first).await?;
            let mut buf = [0u8; 9];
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut buf)).await??;
            assert_eq!(b"frame one", &buf, "reliable={reliable}");

            // The duplicate: the same segment of a frame that has already been emitted.
            remote.write_all(&first).await?;
            remote.write_all(&raw_segment(2, 0, 1, b"frame two")).await?;
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut buf)).await??;
            assert_eq!(b"frame two", &buf, "reliable={reliable}");

            // Give any frame timeout the duplicate might have started a chance to run out.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                0,
                signal.lost_total(),
                "a duplicate is not a loss (reliable={reliable})"
            );
            assert!(!signal.lost_within(Duration::from_secs(30)), "reliable={reliable}");
        }
        Ok(())
    }

    /// A frame far ahead of the one due next is reached, and every id before it counts as lost, on both
    /// socket kinds.
    ///
    /// Frame 1 is delivered, then frame 2^31 arrives: ids `2..2^31` are the gap. This checks the loss
    /// accounting of the whole pipeline, including a reliable socket's state, end to end. It is not the
    /// guard against walking the gap one id per poll: that walk spins inside one `poll_read`, which no
    /// timeout of this test can interrupt, so the sequencer tests, which bound the items they take, are.
    #[test_log::test(tokio::test)]
    async fn a_frame_far_ahead_is_reached_without_walking_the_gap_on_both_socket_kinds() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use tokio::io::AsyncWriteExt;

        const FAR: u32 = 1 << 31;

        for reliable in [false, true] {
            let signal = Arc::new(FrameLossSignal::new());
            let (mut socket, mut remote) = open_raw_receiver(reliable, Duration::from_millis(100), &signal)?;

            let mut buf = [0u8; 9];
            remote.write_all(&raw_segment(1, 0, 1, b"frame one")).await?;
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut buf))
                .await
                .context("the first frame timed out")??;
            assert_eq!(b"frame one", &buf, "reliable={reliable}");

            remote.write_all(&raw_segment(FAR, 0, 1, b"far frame")).await?;
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut buf))
                .await
                .context("the far frame was not reached within the time budget")??;
            assert_eq!(b"far frame", &buf, "reliable={reliable}");

            assert_eq!(
                u64::from(FAR) - 2,
                signal.lost_total(),
                "every id between the two frames is a loss (reliable={reliable})"
            );
        }
        Ok(())
    }

    /// Drives the head-of-line case end to end over the real socket pipeline.
    ///
    /// Segment 0 is dropped, so frame 1 can never be completed, and the sender is deliberately
    /// left **open**: closing it would drain the sequencer through `State::Done`, which discards
    /// missing frames immediately and would hide the very stall under test. Returns how long the
    /// surviving frames took to arrive, and asserts they arrived intact.
    async fn time_delivery_behind_a_lost_frame(max_frames_behind_gap: Option<usize>) -> anyhow::Result<Duration> {
        // hoprd's production value, chosen to clear the ~2 s SURB KeepAlive.
        const FRAME_TIMEOUT: Duration = Duration::from_secs(3);

        let (alice, bob) = setup_alice_bob::<MTU>(
            FaultyNetworkConfig {
                avg_delay: Duration::from_millis(10),
                ids_to_drop: HashSet::from_iter([0_usize]),
                ..Default::default()
            },
            None,
            None,
        );

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            TestTelemetryTracker::default(),
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                frame_timeout: FRAME_TIMEOUT,
                max_frames_behind_gap,
                // The count bound alone: should the network ever reorder, the time bound would
                // take its place and the witness below would stop witnessing.
                adapt_gap_wait: false,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            TestTelemetryTracker::default(),
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        // Everything except the lost first frame.
        let mut received = vec![0u8; DATA_SIZE - FRAME_SIZE];
        let started = std::time::Instant::now();
        bob_socket
            .read_exact(&mut received)
            .timeout(futures_time::time::Duration::from_secs(20))
            .await??;
        let elapsed = started.elapsed();

        assert_eq!(
            &data[FRAME_SIZE..],
            &received,
            "the frames that did arrive must be delivered intact, whenever they are released"
        );

        alice_socket.close().await?;
        bob_socket.close().await?;
        Ok(elapsed)
    }

    /// The fix, at the socket level: frames behind an unfillable gap are released on the evidence
    /// that later frames are queued, not after the frame timeout has run its course.
    #[test_log::test(tokio::test)]
    async fn stateless_socket_should_release_frames_behind_a_gap_without_waiting_for_the_timeout() -> anyhow::Result<()>
    {
        let elapsed = time_delivery_behind_a_lost_frame(Some(2)).await?;
        assert!(
            elapsed < Duration::from_secs(1),
            "frames already received must not wait on a frame that cannot arrive; took {elapsed:?}"
        );
        Ok(())
    }

    /// The witness for the test above: with the bound disabled, the same loss on the same pipeline
    /// stalls for the whole frame timeout. Without this, a fast run could be crediting the fix for
    /// something the network or the harness was doing anyway.
    #[test_log::test(tokio::test)]
    async fn stateless_socket_without_the_gap_bound_should_stall_for_the_whole_frame_timeout() -> anyhow::Result<()> {
        let elapsed = time_delivery_behind_a_lost_frame(None).await?;
        assert!(
            elapsed >= Duration::from_secs(3),
            "the unbounded path is what the fix removes; it must still be observable here, took {elapsed:?}"
        );
        Ok(())
    }

    /// Every 10-byte read of a stateless receiver, with when it completed.
    type StatelessReads = tokio::task::JoinHandle<Vec<(std::time::Instant, [u8; 10])>>;

    /// Opens a stateless receiver over an in-memory transport, read continuously as a Session's
    /// reader does (so each segment is taken in when it arrives): every 10-byte read with when it
    /// completed, until the transport closes.
    fn stateless_reader(adapt_gap_wait: bool) -> anyhow::Result<(StatelessReads, tokio::io::DuplexStream)> {
        use futures::AsyncReadExt;
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (transport, remote) = tokio::io::duplex(1 << 20);
        let mut socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            transport.compat(),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                frame_timeout: Duration::from_secs(3),
                adapt_gap_wait,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 10];
            let mut reads = Vec::new();
            while socket.read_exact(&mut buf).await.is_ok() {
                reads.push((std::time::Instant::now(), buf));
            }
            reads
        });
        Ok((reader, remote))
    }

    /// Sends frames `ids` whole, each as two segments `spread` apart, the frames 750 ms apart.
    async fn send_whole_frames(
        remote: &mut tokio::io::DuplexStream,
        ids: std::ops::RangeInclusive<u32>,
        spread: Duration,
    ) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        for id in ids {
            remote.write_all(&raw_segment(id, 0, 2, b"half-")).await?;
            tokio::time::sleep(spread).await;
            remote.write_all(&raw_segment(id, 1, 2, b"half-")).await?;
            tokio::time::sleep(Duration::from_millis(750).saturating_sub(spread)).await;
        }
        Ok(())
    }

    /// How long frame `before + 2` waits behind lost frame `before + 1`, after `before` frames whose
    /// segments arrived 200 ms apart.
    async fn time_held_behind_a_lost_frame_of_several_segments(
        adapt_gap_wait: bool,
        before: u32,
    ) -> anyhow::Result<Duration> {
        use tokio::io::AsyncWriteExt;

        let (reader, mut remote) = stateless_reader(adapt_gap_wait)?;
        send_whole_frames(&mut remote, 1..=before, Duration::from_millis(200)).await?;

        let started = std::time::Instant::now();
        remote.write_all(&raw_segment(before + 2, 0, 2, b"after")).await?;
        remote.write_all(&raw_segment(before + 2, 1, 2, b"-lost")).await?;
        tokio::time::sleep(Duration::from_millis(3500)).await;
        drop(remote);

        let reads = reader.await?;
        anyhow::ensure!(reads.len() == before as usize + 1, "{} reads", reads.len());
        let (at, last) = reads
            .last()
            .ok_or_else(|| anyhow::anyhow!("the frame after the lost one"))?;
        anyhow::ensure!(last == b"after-lost", "the frame after the lost one");
        Ok(at.duration_since(started))
    }

    /// Frames of several segments rarely arrive out of order, so the sequencer alone would see no
    /// reordering to size its wait by. The spread of a frame's own segments is the spread of the
    /// paths, and bounds how far frames can arrive apart: 200 ms, so once eight frames over six
    /// seconds have shown it, a lost frame holds the next for about 400 ms instead of the whole 3 s
    /// frame timeout.
    #[test_log::test(tokio::test)]
    async fn stateless_socket_should_hold_frames_behind_a_lost_one_for_twice_the_spread_of_its_segments()
    -> anyhow::Result<()> {
        let held = time_held_behind_a_lost_frame_of_several_segments(true, 8).await?;
        assert!(held >= Duration::from_millis(380), "{held:?}");
        assert!(held < Duration::from_millis(1500), "{held:?}");
        Ok(())
    }

    /// The witness: with the adaptation off, the same loss holds the next frame for the whole frame
    /// timeout.
    #[test_log::test(tokio::test)]
    async fn stateless_socket_without_the_adaptive_gap_wait_should_hold_frames_for_the_frame_timeout()
    -> anyhow::Result<()> {
        let held = time_held_behind_a_lost_frame_of_several_segments(false, 8).await?;
        assert!(held >= Duration::from_millis(2950), "{held:?}");
        Ok(())
    }

    /// One frame says little about the paths a Session will take: a frame lost right after it still
    /// holds the next for the whole frame timeout.
    #[test_log::test(tokio::test)]
    async fn stateless_socket_should_wait_the_whole_timeout_before_it_has_seen_enough_reordering() -> anyhow::Result<()>
    {
        let held = time_held_behind_a_lost_frame_of_several_segments(true, 1).await?;
        assert!(held >= Duration::from_millis(2950), "{held:?}");
        Ok(())
    }

    /// A frame given up while its last segment was still on the way never completes: the segment is
    /// dropped as already seen. Noticing it there is what lengthens a wait that was too short.
    #[test_log::test(tokio::test)]
    async fn a_segment_after_its_frames_gap_was_given_up_should_lengthen_the_wait() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let (reader, mut remote) = stateless_reader(true)?;
        // Eight frames over six seconds, 100 ms between their segments: a 250 ms wait.
        send_whole_frames(&mut remote, 1..=8, Duration::from_millis(100)).await?;

        // Frame 9's second segment comes 700 ms after its first: frame 9 is given up after 250 ms ...
        remote.write_all(&raw_segment(9, 0, 2, b"late-")).await?;
        remote.write_all(&raw_segment(10, 0, 2, b"ten-h")).await?;
        remote.write_all(&raw_segment(10, 1, 2, b"alf-x")).await?;
        tokio::time::sleep(Duration::from_millis(700)).await;
        // ... and its segment, coming now, lengthens the wait to about 2 x 700 ms.
        remote.write_all(&raw_segment(9, 1, 2, b"frame")).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Frame 11 is lost; frame 12 waits the longer wait.
        let started = std::time::Instant::now();
        remote.write_all(&raw_segment(12, 0, 2, b"twelv")).await?;
        remote.write_all(&raw_segment(12, 1, 2, b"e-end")).await?;
        tokio::time::sleep(Duration::from_millis(3500)).await;
        drop(remote);

        let reads = reader.await?;
        assert!(
            !reads.iter().any(|(_, buf)| buf == b"late-frame"),
            "a frame given up is not delivered late"
        );
        let (at, last) = reads.last().ok_or_else(|| anyhow::anyhow!("frames delivered"))?;
        assert_eq!(b"twelve-end", last);
        let held = at.duration_since(started);
        assert!(
            held >= Duration::from_millis(1200),
            "the late segment must lengthen the wait: {held:?}"
        );
        assert!(held < Duration::from_millis(2500), "{held:?}");
        Ok(())
    }

    /// Writes into a channel that holds one packet, so the socket queues whatever the link has not taken.
    struct BlockingLinkWriter(futures::channel::mpsc::Sender<Box<[u8]>>);

    impl futures::io::AsyncWrite for BlockingLinkWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            futures::ready!(self.0.poll_ready(cx)).map_err(std::io::Error::other)?;
            self.0.start_send(buf.into()).map_err(std::io::Error::other)?;
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(mut self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.0.close_channel();
            Poll::Ready(Ok(()))
        }
    }

    /// A reliable socket must recover a lost frame while its own egress is backlogged (hoprnet#8861).
    ///
    /// The link takes one packet per `PACKET_TIME`, loses the first copy of one frame in a burst and of the
    /// first frame after it, and no acknowledgement returns, so every frame is retransmitted. A retransmission
    /// that waits behind the backlog arrives after the receiver has given up the gap.
    #[test_log::test(tokio::test)]
    async fn stateful_socket_should_recover_a_lost_frame_while_its_egress_is_backlogged() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use hopr_utils::network_types::utils::DuplexIO;

        const PACKET_TIME: Duration = Duration::from_millis(2);
        const BURST: usize = 300;
        const AFTER: usize = 20;
        // Frames whose first copy is lost: one in the burst, and the first one written after it.
        const LOST: [FrameId; 2] = [BURST as FrameId / 2, BURST as FrameId + 1];

        let (alice_tx, mut alice_out) = futures::channel::mpsc::channel::<Box<[u8]>>(0);
        let (bob_in, bob_rx) = futures::channel::mpsc::unbounded::<std::io::Result<Box<[u8]>>>();
        let link = tokio::spawn(async move {
            let mut lost = HashSet::from(LOST);
            while let Some(packet) = alice_out.next().await {
                tokio::time::sleep(PACKET_TIME).await;
                if let Ok(SessionMessage::<MTU>::Segment(segment)) = SessionMessage::try_from(packet.as_ref())
                    && lost.remove(&segment.frame_id)
                {
                    continue;
                }
                if bob_in.unbounded_send(Ok(packet)).is_err() {
                    break;
                }
            }
        });

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(20),
            max_outgoing_frame_retries: 2,
            ..Default::default()
        };
        let mut alice = SessionSocket::<MTU, _>::new(
            DuplexIO(
                BlockingLinkWriter(alice_tx),
                futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
            ),
            AcknowledgementState::new("alice", ack_cfg),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        // Bob's acknowledgements are lost, and he gives up a gap well before the backlog drains.
        let mut bob = SessionSocket::<MTU, _>::new(
            DuplexIO(futures::io::sink(), bob_rx.into_async_read()),
            AcknowledgementState::new("bob", ack_cfg),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                frame_timeout: Duration::from_millis(200),
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        for (batch, frames) in [("burst", BURST), ("frames after the burst", AFTER)] {
            let data = (0..frames * FRAME_SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            alice.write_all(&data).await.context("write")?;
            alice.flush().await.context("flush")?;

            let mut received = vec![0u8; data.len()];
            bob.read_exact(&mut received)
                .timeout(futures_time::time::Duration::from_secs(10))
                .await
                .with_context(|| format!("bob did not receive every frame of the {batch}"))?
                .context("read")?;
            anyhow::ensure!(received == data, "the {batch} arrived corrupted");
        }

        link.abort();
        Ok(())
    }

    /// With control always ready, fresh items are still served once per `MAX_CONSECUTIVE_CONTROL + 1`.
    #[tokio::test]
    async fn control_first_should_not_starve_fresh_items() {
        let control = futures::stream::repeat("control");
        let fresh = futures::stream::repeat("fresh");
        let merged = control_first(control, fresh)
            .take(10 * (MAX_CONSECUTIVE_CONTROL + 1))
            .collect::<Vec<_>>()
            .await;

        assert!(merged.chunks(MAX_CONSECUTIVE_CONTROL + 1).all(|w| w.contains(&"fresh")));
        assert_eq!("control", merged[0], "control goes first");
    }

    /// Once the fresh segments have ended, the drain is reported before the next control message goes out, though
    /// control messages keep coming and the egress never runs out of items to send.
    #[tokio::test]
    async fn the_drain_should_be_reported_while_control_messages_keep_coming() -> anyhow::Result<()> {
        let (drained_tx, drained_rx) = futures::channel::oneshot::channel::<()>();
        let drained_rx = Arc::new(parking_lot::Mutex::new(drained_rx));
        // For each item the transport takes, whether the drain had been reported by then.
        let reported_at_send = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let transport = futures::sink::unfold(false, {
            let (drained_rx, reported_at_send) = (drained_rx.clone(), reported_at_send.clone());
            move |reported: bool, _: u8| {
                let reported = reported || matches!(drained_rx.lock().try_recv(), Ok(Some(())));
                reported_at_send.lock().push(reported);
                futures::future::ready(Ok::<_, std::convert::Infallible>(reported))
            }
        });
        let sink = DrainSignalSink {
            inner: Box::pin(transport),
            fresh_ended: Arc::new(AtomicBool::new(true)),
            drained: Some(drained_tx),
            drain_done: Default::default(),
        };

        let control = futures::stream::iter(vec![Ok(0u8); 100]).chain(futures::stream::pending());
        let _ = tokio::time::timeout(Duration::from_millis(100), control.forward(sink)).await;

        let reported_at_send = reported_at_send.lock();
        anyhow::ensure!(reported_at_send.len() == 100, "{} items sent", reported_at_send.len());
        anyhow::ensure!(
            reported_at_send[0],
            "the drain was not reported while {} control messages went out",
            reported_at_send.iter().filter(|reported| !**reported).count()
        );
        Ok(())
    }

    /// A link that takes one packet per `PACKET_TIME` and records the segments it took, until `torn_down` is set.
    ///
    /// From then on every write fails, as the writes of a Session do once the manager has released its slot.
    struct TearDownLink {
        busy: Pin<Box<tokio::time::Sleep>>,
        taken: Arc<parking_lot::Mutex<Vec<Segment>>>,
        torn_down: Arc<std::sync::atomic::AtomicBool>,
    }

    impl TearDownLink {
        const PACKET_TIME: Duration = Duration::from_millis(2);
    }

    impl futures::io::AsyncWrite for TearDownLink {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            futures::ready!(self.busy.as_mut().poll(cx));
            if self.torn_down.load(std::sync::atomic::Ordering::SeqCst) {
                return Poll::Ready(Err(std::io::Error::other("the session's slot was torn down")));
            }
            self.busy.set(tokio::time::sleep(Self::PACKET_TIME));
            if let SessionMessage::<MTU>::Segment(segment) =
                SessionMessage::try_from(buf).map_err(std::io::Error::other)?
            {
                self.taken.lock().push(segment);
            }
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.torn_down.load(std::sync::atomic::Ordering::SeqCst) {
                return Poll::Ready(Err(std::io::Error::other("the session's slot was torn down")));
            }
            Poll::Ready(Ok(()))
        }
    }

    /// The Session manager tears the transport down as soon as `close` returns, so whatever the link has not taken
    /// by then is lost, the terminating segment included.
    #[test_log::test(tokio::test)]
    async fn stateful_socket_close_should_return_after_the_transport_took_every_segment() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use hopr_utils::network_types::utils::DuplexIO;

        const FRAMES: usize = 100;

        let taken = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let torn_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut alice = SessionSocket::<MTU, _>::new(
            DuplexIO(
                TearDownLink {
                    busy: Box::pin(tokio::time::sleep(TearDownLink::PACKET_TIME)),
                    taken: taken.clone(),
                    torn_down: torn_down.clone(),
                },
                futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
            ),
            AcknowledgementState::new("alice", AcknowledgementStateConfig::default()),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let data = (0..FRAMES * FRAME_SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        alice.write_all(&data).await.context("write")?;
        alice.flush().await.context("flush")?;
        tokio::time::timeout(Duration::from_secs(10), alice.close())
            .await
            .context("close did not return")?
            .context("close")?;
        torn_down.store(true, std::sync::atomic::Ordering::SeqCst);

        // No acknowledgement returns, so a frame can also have been taken a second time.
        let taken = taken
            .lock()
            .iter()
            .map(|segment| (segment.id(), segment.data.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let sent = taken.values().flat_map(|data| data.iter().copied()).collect::<Vec<_>>();
        anyhow::ensure!(
            sent == data,
            "{} of {} bytes taken before close returned",
            sent.len(),
            data.len()
        );
        let last = taken.keys().next_back().context("no segment taken")?;
        anyhow::ensure!(
            last.0 as usize == FRAMES + 1,
            "no terminating segment taken before close returned"
        );
        Ok(())
    }

    /// A close does not wait for queued segments that a failing transport will never take.
    #[test_log::test(tokio::test)]
    async fn stateful_socket_close_should_return_when_the_transport_fails() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use hopr_utils::network_types::utils::DuplexIO;

        let mut alice = SessionSocket::<MTU, _>::new(
            DuplexIO(
                TearDownLink {
                    busy: Box::pin(tokio::time::sleep(TearDownLink::PACKET_TIME)),
                    taken: Default::default(),
                    torn_down: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                },
                futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
            ),
            AcknowledgementState::new("alice", AcknowledgementStateConfig::default()),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        // Whether the write still fits in the queue or already sees the failed egress does not matter here.
        let _ = alice.write_all(&[7u8; 10 * FRAME_SIZE]).await;
        let _ = alice.flush().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), alice.close())
            .await
            .context("close waited for segments the failed transport will never take")?;
        Ok(())
    }

    /// A transport that fails after the socket was drained loses nothing, so only a failure before it is an error.
    #[tokio::test]
    async fn a_transport_failure_is_an_error_only_before_the_socket_was_drained() -> anyhow::Result<()> {
        use hopr_utils::network_types::utils::DuplexIO;
        use test_log::tracing_subscriber::{Layer, layer::SubscriberExt};

        const EGRESS_FAILED: &str = "error while processing outgoing packets";
        const EGRESS_ENDED_DRAINED: &str = "outgoing packet processing ended after the socket was drained";

        /// Records the level and message of every event.
        struct Events(Arc<parking_lot::Mutex<Vec<(tracing::Level, String)>>>);

        impl<S: tracing::Subscriber> Layer<S> for Events {
            fn on_event(&self, event: &tracing::Event<'_>, _: test_log::tracing_subscriber::layer::Context<'_, S>) {
                struct Message(String);
                impl tracing::field::Visit for Message {
                    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                        if field.name() == "message" {
                            self.0 = format!("{value:?}");
                        }
                    }
                }
                let mut message = Message(String::new());
                event.record(&mut message);
                self.0.lock().push((*event.metadata().level(), message.0));
            }
        }

        // Closes a socket over a link that is torn down before or after the close, and returns the level at which
        // the end of its egress was logged.
        async fn egress_end_level(torn_down_before_close: bool) -> anyhow::Result<tracing::Level> {
            let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let _subscriber =
                tracing::subscriber::set_default(test_log::tracing_subscriber::registry().with(Events(events.clone())));

            let torn_down = Arc::new(std::sync::atomic::AtomicBool::new(torn_down_before_close));
            let mut alice = SessionSocket::<MTU, _>::new(
                DuplexIO(
                    TearDownLink {
                        busy: Box::pin(tokio::time::sleep(TearDownLink::PACKET_TIME)),
                        taken: Default::default(),
                        torn_down: torn_down.clone(),
                    },
                    futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
                ),
                AcknowledgementState::new("alice", AcknowledgementStateConfig::default()),
                SessionSocketConfig {
                    frame_size: FRAME_SIZE,
                    ..Default::default()
                },
                None,
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?;
            let _ = alice.write_all(&[7u8; 10 * FRAME_SIZE]).await;
            let _ = alice.flush().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), alice.close()).await?;
            torn_down.store(true, std::sync::atomic::Ordering::SeqCst);
            // Ends the egress, which then closes the torn down link.
            drop(alice);

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let level = events
                        .lock()
                        .iter()
                        .find(|(_, message)| message == EGRESS_FAILED || message == EGRESS_ENDED_DRAINED)
                        .map(|(level, _)| *level);
                    if let Some(level) = level {
                        return level;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("the end of the egress was not logged"))
        }

        assert_eq!(
            tracing::Level::ERROR,
            egress_end_level(true).await?,
            "torn down before the close"
        );
        assert_eq!(
            tracing::Level::DEBUG,
            egress_end_level(false).await?,
            "torn down after the close"
        );
        Ok(())
    }

    /// Dropping a stateful socket releases its state and ends the egress task, which closes the transport.
    #[test_log::test(tokio::test)]
    async fn stateful_socket_drop_should_end_its_egress_task() -> anyhow::Result<()> {
        use hopr_utils::network_types::utils::DuplexIO;

        let (link_tx, mut link_rx) = futures::channel::mpsc::channel::<Box<[u8]>>(8);
        let alice = SessionSocket::<MTU, _>::new(
            DuplexIO(
                BlockingLinkWriter(link_tx),
                futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
            ),
            AcknowledgementState::new("alice", AcknowledgementStateConfig::default()),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        drop(alice);

        // The egress task closes the transport (and so the link) once it ends.
        tokio::time::timeout(Duration::from_secs(5), async {
            while link_rx.next().await.is_some() {}
        })
        .await
        .map_err(|_| anyhow::anyhow!("the egress task outlived the socket"))?;
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateful_socket_unidirectional_should_should_not_skip_missing_frames() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(
            FaultyNetworkConfig {
                avg_delay: Duration::from_millis(10),
                ids_to_drop: HashSet::from_iter([0_usize]),
                ..Default::default()
            },
            None,
            None,
        );

        let alice_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            ..Default::default()
        };

        let bob_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(1000),
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(10),
            acknowledgement_delay: Duration::from_millis(40),
            ..Default::default()
        };

        let mut alice_socket = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            alice_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            bob_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;

        let data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();

        let alice_jh = tokio::spawn(async move {
            alice_socket
                .write_all(&data)
                .timeout(futures_time::time::Duration::from_secs(5))
                .await??;

            alice_socket.flush().await?;

            // Alice has to keep reading so that it is ready for retransmitting
            let mut vec = Vec::new();
            alice_socket.read_to_end(&mut vec).await?;
            alice_socket.close().await?;

            Ok::<_, std::io::Error>(vec)
        });

        let mut bob_data = [0u8; DATA_SIZE];
        bob_socket
            .read_exact(&mut bob_data)
            .timeout(futures_time::time::Duration::from_secs(5))
            .await??;
        assert_eq!(data, bob_data);

        bob_socket.close().await?;

        let alice_recv = alice_jh.await??;
        assert!(alice_recv.is_empty());

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_socket_bidirectional_should_should_skip_missing_frames() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(
            FaultyNetworkConfig {
                avg_delay: Duration::from_millis(10),
                ids_to_drop: HashSet::from_iter([0_usize]),
                ..Default::default()
            },
            None,
            None,
        );

        let alice_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(55),
            ..Default::default()
        };

        let bob_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(55),
            ..Default::default()
        };

        #[cfg(feature = "telemetry")]
        let (alice_tracker, bob_tracker) = (TestTelemetryTracker::default(), TestTelemetryTracker::default());

        let mut alice_socket = SessionSocket::<MTU, _>::new_stateless(
            "alice",
            alice,
            alice_cfg,
            None,
            #[cfg(feature = "telemetry")]
            alice_tracker.clone(),
        )?;
        let mut bob_socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            bob,
            bob_cfg,
            None,
            #[cfg(feature = "telemetry")]
            bob_tracker.clone(),
        )?;

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        alice_socket
            .write_all(&alice_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        alice_socket.flush().await?;

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        bob_socket
            .write_all(&bob_sent_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;
        bob_socket.flush().await?;

        alice_socket.close().await?;
        bob_socket.close().await?;

        let mut alice_recv_data = Vec::with_capacity(DATA_SIZE);
        alice_socket
            .read_to_end(&mut alice_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;

        let mut bob_recv_data = Vec::with_capacity(DATA_SIZE);
        bob_socket
            .read_to_end(&mut bob_recv_data)
            .timeout(futures_time::time::Duration::from_secs(2))
            .await??;

        // The whole first frame is discarded due to the missing first segment. A frame is a whole
        // number of segments, so the data lost is exactly the frame size.
        let segment_payload = FRAME_SIZE;
        assert_eq!(bob_sent_data.len() - segment_payload, alice_recv_data.len());
        assert_eq!(&bob_sent_data[segment_payload..], &alice_recv_data);

        assert_eq!(alice_sent_data.len() - segment_payload, bob_recv_data.len());
        assert_eq!(&alice_sent_data[segment_payload..], &bob_recv_data);

        #[cfg(feature = "telemetry")]
        {
            insta::assert_yaml_snapshot!(alice_tracker);
            insta::assert_yaml_snapshot!(bob_tracker);
        }

        Ok(())
    }

    //#[test_log::test(tokio::test)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn stateful_socket_bidirectional_should_should_not_skip_missing_frames() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(
            FaultyNetworkConfig {
                avg_delay: Duration::from_millis(10),
                ids_to_drop: HashSet::from_iter([0_usize]),
                ..Default::default()
            },
            None,
            None,
        );

        // use hopr_network_types::capture::PcapIoExt;
        // let (alice, bob) = (alice.capture("alice.pcap"), bob.capture("bob.pcap"));

        let alice_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(1000),
            ..Default::default()
        };

        let bob_cfg = SessionSocketConfig {
            frame_size: FRAME_SIZE,
            frame_timeout: Duration::from_millis(1000),
            ..Default::default()
        };

        let ack_cfg = AcknowledgementStateConfig {
            expected_packet_latency: Duration::from_millis(10),
            acknowledgement_delay: Duration::from_millis(40),
            ..Default::default()
        };

        let (mut alice_rx, mut alice_tx) = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::new("alice", ack_cfg),
            alice_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?
        .split();

        let (mut bob_rx, mut bob_tx) = SessionSocket::<MTU, _>::new(
            bob,
            AcknowledgementState::new("bob", ack_cfg),
            bob_cfg,
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?
        .split();

        let alice_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        let (alice_data_tx, alice_recv_data) = futures::channel::oneshot::channel();
        let alice_rx_jh = tokio::spawn(async move {
            let mut alice_recv_data = vec![0u8; DATA_SIZE];
            alice_rx.read_exact(&mut alice_recv_data).await?;
            alice_data_tx
                .send(alice_recv_data)
                .map_err(|_| std::io::Error::other("tx error"))?;

            // Keep reading until the socket is closed
            alice_rx.read_to_end(&mut Vec::new()).await?;
            Ok::<_, std::io::Error>(())
        });

        let bob_sent_data = hopr_types::crypto_random::random_bytes::<DATA_SIZE>();
        let (bob_data_tx, bob_recv_data) = futures::channel::oneshot::channel();
        let bob_rx_jh = tokio::spawn(async move {
            let mut bob_recv_data = vec![0u8; DATA_SIZE];
            bob_rx.read_exact(&mut bob_recv_data).await?;
            bob_data_tx
                .send(bob_recv_data)
                .map_err(|_| std::io::Error::other("tx error"))?;

            // Keep reading until the socket is closed
            bob_rx.read_to_end(&mut Vec::new()).await?;
            Ok::<_, std::io::Error>(())
        });

        let alice_tx_jh = tokio::spawn(async move {
            alice_tx
                .write_all(&alice_sent_data)
                .timeout(futures_time::time::Duration::from_secs(2))
                .await??;
            alice_tx.flush().await?;

            // Once all data is sent, wait for the other side to receive it and close the socket
            let out = alice_recv_data.await.map_err(|_| std::io::Error::other("rx error"))?;
            alice_tx.close().await?;
            tracing::info!("alice closed");
            Ok::<_, std::io::Error>(out)
        });

        let bob_tx_jh = tokio::spawn(async move {
            bob_tx
                .write_all(&bob_sent_data)
                .timeout(futures_time::time::Duration::from_secs(2))
                .await??;
            bob_tx.flush().await?;

            // Once all data is sent, wait for the other side to receive it and close the socket
            let out = bob_recv_data.await.map_err(|_| std::io::Error::other("rx error"))?;
            bob_tx.close().await?;
            tracing::info!("bob closed");
            Ok::<_, std::io::Error>(out)
        });

        let (alice_recv_data, bob_recv_data, a, b) =
            futures::future::try_join4(alice_tx_jh, bob_tx_jh, alice_rx_jh, bob_rx_jh)
                .timeout(futures_time::time::Duration::from_secs(4))
                .await??;

        assert_eq!(&alice_sent_data, bob_recv_data?.as_slice());
        assert_eq!(&bob_sent_data, alice_recv_data?.as_slice());
        assert!(a.is_ok());
        assert!(b.is_ok());

        Ok(())
    }

    // ---- stream base ----

    /// A terminating segment message, as it arrives off the wire.
    fn raw_terminating(frame_id: u32) -> Vec<u8> {
        Vec::from(SessionMessage::<MTU>::Segment(crate::protocol::Segment::terminating(
            frame_id,
        )))
    }

    /// Opens the receive side of a stateless socket expecting `stream_base`, with a gap bound of 256 frames.
    fn open_based_receiver(
        stream_base: Option<FrameId>,
        frame_timeout: Duration,
        signal: &Arc<FrameLossSignal>,
    ) -> anyhow::Result<(SessionSocket<MTU, Stateless<MTU>>, tokio::io::DuplexStream)> {
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (transport, remote) = tokio::io::duplex(1 << 20);
        let socket = SessionSocket::<MTU, _>::new_stateless(
            "bob",
            transport.compat(),
            SessionSocketConfig {
                frame_size: FRAME_SIZE,
                frame_timeout,
                max_frames_behind_gap: Some(256),
                stream_base,
                ..Default::default()
            },
            Some(signal.clone()),
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        Ok((socket, remote))
    }

    /// Reads exactly `expected.len()` bytes and compares them.
    async fn expect_read(socket: &mut (impl futures::io::AsyncRead + Unpin), expected: &[u8]) -> anyhow::Result<()> {
        let mut buf = vec![0u8; expected.len()];
        anyhow::Context::context(
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut buf)).await,
            "timed out waiting for data",
        )??;
        assert_eq!(expected, buf.as_slice());
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stream_progress_should_track_the_highest_frame_id_in_both_directions() -> anyhow::Result<()> {
        let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);
        let alice_progress = StreamProgress::default();
        let bob_progress = StreamProgress::default();
        let cfg = SessionSocketConfig {
            stream_base: Some(100),
            ..Default::default()
        };
        let mut alice = SessionSocket::<MTU, _>::new_stateless_tracked(
            "alice",
            alice,
            cfg,
            None,
            Some(alice_progress.clone()),
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        let mut bob = SessionSocket::<MTU, _>::new_stateless_tracked(
            "bob",
            bob,
            cfg,
            None,
            Some(bob_progress.clone()),
            #[cfg(feature = "telemetry")]
            NoopTracker,
        )?;
        assert_eq!(
            (0, 0),
            (alice_progress.highest_received(), alice_progress.highest_sent())
        );

        for data in [b"one".as_slice(), b"two", b"three"] {
            alice.write_all(data).await?;
            alice.flush().await?;
            expect_read(&mut bob, data).await?;
        }
        assert_eq!(102, alice_progress.highest_sent());
        assert_eq!(102, bob_progress.highest_received());
        assert_eq!(0, bob_progress.highest_sent());
        assert_eq!(0, alice_progress.highest_received());
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stream_base_should_number_the_first_sent_frame_with_the_base() -> anyhow::Result<()> {
        use crate::protocol::{Segment, SeqIndicator};

        for (base, expected_first) in [
            (None, 1),
            (Some(1), 1),
            (Some(5000), 5000),
            (Some(MAX_STREAM_BASE), MAX_STREAM_BASE),
        ] {
            let (alice, bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);
            let mut socket = SessionSocket::<MTU, _>::new_stateless(
                "alice",
                alice,
                SessionSocketConfig {
                    stream_base: base,
                    ..Default::default()
                },
                None,
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )?;
            socket.write_all(b"first").await?;
            socket.flush().await?;
            socket.write_all(b"second").await?;
            socket.flush().await?;
            socket.close().await?;

            let messages = futures::TryStreamExt::try_collect::<Vec<_>>(asynchronous_codec::FramedRead::new(
                bob,
                SessionCodec::<MTU>,
            ))
            .timeout(futures_time::time::Duration::from_secs(5))
            .await??;
            let segment = |id: u32, data: &[u8]| {
                SessionMessage::Segment(Segment {
                    frame_id: id,
                    seq_idx: 0,
                    seq_flags: SeqIndicator::new_with_flags(1, false),
                    data: data.to_vec().into_boxed_slice(),
                })
            };
            assert_eq!(
                messages,
                vec![
                    segment(expected_first, b"first"),
                    segment(expected_first + 1, b"second"),
                    SessionMessage::Segment(Segment::terminating(expected_first + 2)),
                ],
                "base={base:?}"
            );
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stream_base_should_deliver_the_stream_in_order_and_drop_every_predecessor_frame() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let signal = Arc::new(FrameLossSignal::new());
        let (mut socket, mut remote) = open_based_receiver(Some(1000), Duration::from_secs(30), &signal)?;

        // Predecessor frames (data and terminating) before, between and after the new stream's frames,
        // the new stream's own frames out of order.
        remote.write_all(&raw_segment(900, 0, 1, b"old 900")).await?;
        remote.write_all(&raw_terminating(6)).await?;
        remote.write_all(&raw_segment(1000, 0, 1, b"new 1000")).await?;
        remote.write_all(&raw_terminating(999)).await?;
        remote.write_all(&raw_segment(1002, 0, 1, b"new 1002")).await?;
        remote.write_all(&raw_segment(999, 0, 1, b"old 999")).await?;
        remote.write_all(&raw_segment(1001, 0, 1, b"new 1001")).await?;
        remote.write_all(&raw_terminating(1)).await?;
        remote.write_all(&raw_segment(5, 0, 1, b"old 5")).await?;

        expect_read(&mut socket, b"new 1000").await?;
        expect_read(&mut socket, b"new 1001").await?;
        expect_read(&mut socket, b"new 1002").await?;

        // The successor's own terminating frame still closes the stream, and a late predecessor one does not.
        remote.write_all(&raw_terminating(1003)).await?;
        let mut buf = [0u8; 8];
        assert_eq!(
            0,
            tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf)).await??
        );

        assert_eq!(0, signal.lost_total(), "predecessor frames are not a loss");
        Ok(())
    }

    /// Review finding: a delayed predecessor frame 900 was admitted by the guard's window, and the gap rule
    /// (`max_frames_behind_gap` = 256) then discarded the successor's frames. Below the base it is just old.
    #[test_log::test(tokio::test)]
    async fn a_delayed_predecessor_frame_should_not_discard_the_successor_frames() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let signal = Arc::new(FrameLossSignal::new());
        let (mut socket, mut remote) = open_based_receiver(Some(1 << 16), Duration::from_secs(30), &signal)?;

        remote.write_all(&raw_segment(900, 0, 1, b"old 900")).await?;
        for id in (1u32 << 16)..(1u32 << 16) + 900 {
            remote.write_all(&raw_segment(id, 0, 1, &id.to_be_bytes())).await?;
        }
        for id in (1u32 << 16)..(1u32 << 16) + 900 {
            expect_read(&mut socket, &id.to_be_bytes()).await?;
        }
        assert_eq!(0, signal.lost_total());
        Ok(())
    }

    /// Review finding: an in-order predecessor FIN numbered 6 that arrived after successor frames 1-5 closed the
    /// successor. With a base above 6, it is dropped.
    #[test_log::test(tokio::test)]
    async fn a_predecessor_fin_arriving_after_new_frames_should_not_close_the_successor() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let signal = Arc::new(FrameLossSignal::new());
        let (mut socket, mut remote) = open_based_receiver(Some(100), Duration::from_secs(30), &signal)?;

        for id in 100..105u32 {
            remote.write_all(&raw_segment(id, 0, 1, &id.to_be_bytes())).await?;
        }
        remote.write_all(&raw_terminating(6)).await?;
        remote.write_all(&raw_segment(105, 0, 1, &105u32.to_be_bytes())).await?;
        for id in 100..106u32 {
            expect_read(&mut socket, &id.to_be_bytes()).await?;
        }
        assert_eq!(0, signal.lost_total());
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn a_lost_first_frame_should_be_handled_by_the_gap_rule_with_a_stream_base() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let signal = Arc::new(FrameLossSignal::new());
        let (mut socket, mut remote) = open_based_receiver(Some(5000), Duration::from_millis(100), &signal)?;

        // Frame 5000 never arrives; the predecessor's frames do, which change nothing about that.
        remote.write_all(&raw_segment(4999, 0, 1, b"old")).await?;
        remote.write_all(&raw_segment(5001, 0, 1, b"new 5001")).await?;
        remote.write_all(&raw_segment(5002, 0, 1, b"new 5002")).await?;

        expect_read(&mut socket, b"new 5001").await?;
        expect_read(&mut socket, b"new 5002").await?;
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn no_stream_base_should_start_at_frame_one() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let signal = Arc::new(FrameLossSignal::new());
        let (mut socket, mut remote) = open_based_receiver(None, Duration::from_secs(30), &signal)?;
        // 1 is accepted and delivered first, and no frame is treated as predecessor
        remote.write_all(&raw_segment(2, 0, 1, b"two")).await?;
        remote.write_all(&raw_segment(1, 0, 1, b"one")).await?;
        expect_read(&mut socket, b"one").await?;
        expect_read(&mut socket, b"two").await?;
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn an_invalid_stream_base_should_be_rejected() -> anyhow::Result<()> {
        let signal = Arc::new(FrameLossSignal::new());
        for base in [0, MAX_STREAM_BASE + 1, FrameId::MAX] {
            let result = open_based_receiver(Some(base), Duration::from_secs(1), &signal);
            assert!(
                matches!(result, Err(e) if e.downcast_ref::<SessionError>().is_some_and(|e| matches!(e, SessionError::InvalidConfig(_)))),
                "base {base} must be rejected"
            );
        }
        assert!(open_based_receiver(Some(1), Duration::from_secs(1), &signal).is_ok());
        assert!(open_based_receiver(Some(MAX_STREAM_BASE), Duration::from_secs(1), &signal).is_ok());
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn the_stateful_socket_should_reject_a_stream_base() -> anyhow::Result<()> {
        let (alice, _bob) = setup_alice_bob::<MTU>(FaultyNetworkConfig::default(), None, None);
        let result = SessionSocket::<MTU, _>::new(
            alice,
            AcknowledgementState::<MTU>::new("alice", AcknowledgementStateConfig::default()),
            SessionSocketConfig {
                stream_base: Some(10),
                ..Default::default()
            },
            None,
            #[cfg(feature = "telemetry")]
            NoopTracker,
        );
        assert!(matches!(result, Err(SessionError::InvalidConfig(_))));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn an_invalid_reorder_config_should_be_rejected_when_the_gap_wait_adapts() -> anyhow::Result<()> {
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let open = |adapt_gap_wait: bool, reorder: ReorderConfig| {
            let (transport, _remote) = tokio::io::duplex(1024);
            SessionSocket::<MTU, _>::new_stateless(
                "bob",
                transport.compat(),
                SessionSocketConfig {
                    frame_timeout: Duration::from_secs(1),
                    adapt_gap_wait,
                    reorder,
                    ..Default::default()
                },
                None,
                #[cfg(feature = "telemetry")]
                NoopTracker,
            )
            .map(|_| ())
        };
        let default = ReorderConfig::default();
        let invalid = [
            ReorderConfig { factor: 0, ..default },
            ReorderConfig {
                min_samples: 0,
                ..default
            },
            ReorderConfig {
                memory: default.min_observation - Duration::from_millis(1),
                ..default
            },
        ];
        for cfg in invalid {
            assert!(
                matches!(open(true, cfg), Err(SessionError::InvalidConfig(_))),
                "{cfg:?}"
            );
            assert!(open(false, cfg).is_ok(), "ignored with the adaptation off: {cfg:?}");
        }
        // Boundaries are valid, a floor above the frame timeout included.
        let edge = ReorderConfig {
            factor: 1,
            min_samples: 1,
            floor: Duration::from_secs(5),
            memory: default.min_observation,
            ..default
        };
        assert!(open(true, edge).is_ok());
        Ok(())
    }
}
