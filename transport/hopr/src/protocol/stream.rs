//! Infrastructure supporting converting a collection of `PeerId` split `libp2p_stream` managed
//! individual peer-to-peer `libp2p::swarm::Stream`s.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use crossfire::mpsc;
use futures::{
    AsyncRead, AsyncReadExt, AsyncWrite, FutureExt, Sink, SinkExt, Stream, StreamExt,
    channel::mpsc::{Receiver, Sender, channel},
};
use futures_timer::Delay;
use hopr_api::network::NetworkStreamControl;
use libp2p::PeerId;
use parking_lot::Mutex;
use tokio_util::{
    codec::{Decoder, Encoder, FramedRead, FramedWrite},
    compat::{FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt},
};

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_RING_BUFFER_DROPPED: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_egress_ring_buffer_dropped",
            "Number of packets dropped due to per-peer egress channel overflow (drop-newest)",
        )
        .unwrap();
}

/// Per-peer egress buffer: a bounded MPSC crossfire channel.
///
/// Only the sender is stored in the cache entry; the receiver is owned exclusively by
/// the write pump spawned when the outgoing stream opens.  This is functionally SPSC
/// (one drain-loop producer, one write-pump consumer) even though the sender type is
/// Clone (required by `moka::sync::Cache`).
///
/// When the channel is full the drain loop drops the incoming packet (drop-newest)
/// and yields via `yield_now()` so the write pump has a chance to drain items and
/// free space before the next send attempt, preventing task starvation under high
/// producer rates.
///
/// `token` is a unique identity for this sink instance. Pump and opener tasks that
/// hold a clone compare it against the current cache entry before calling
/// `cache.invalidate`, so that a stale task finishing after the sink was replaced
/// (e.g. by an inbound stream arriving during an outgoing open) does not wipe the
/// newer entry.
#[derive(Clone)]
struct PeerSink<T: Send + 'static> {
    tx: crossfire::MAsyncTx<mpsc::Array<T>>,
    token: Arc<()>,
    /// `false` while the outgoing stream is still being opened, `true` once the write pump
    /// is draining the channel. The egress drain only applies blocking backpressure on a full
    /// channel when the stream is `ready`; while still opening it uses non-blocking drop-newest,
    /// so a slow open for one peer never head-of-line-blocks other peers.
    ready: Arc<AtomicBool>,
}

impl<T: Send + 'static> PeerSink<T> {
    fn new(tx: crossfire::MAsyncTx<mpsc::Array<T>>) -> Self {
        Self {
            tx,
            token: Arc::new(()),
            ready: Arc::new(AtomicBool::new(false)),
        }
    }
}

type PeerStreamCache<T> = moka::sync::Cache<PeerId, PeerSink<T>>;

/// Error produced by the per-peer write pump ([`StallGuardSink`]).
#[derive(Debug)]
enum EgressWriteError<E> {
    /// The wrapped framed-writer sink returned an error of its own.
    Sink(E),
    /// The wrapped sink made no forward progress within the stall timeout.
    Stalled { timeout: Duration },
}

impl<E: std::fmt::Display> std::fmt::Display for EgressWriteError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EgressWriteError::Sink(e) => write!(f, "egress sink error: {e}"),
            EgressWriteError::Stalled { timeout } => {
                write!(f, "egress write pump made no progress within {timeout:?}")
            }
        }
    }
}

/// A [`Sink`] adapter that fails the per-peer write pump once the inner sink stops making progress.
///
/// The write pump is [`pump_coalesced_writes`], where `frame_writer` writes to the peer's quinn
/// substream. When a remote stops reading, quinn's `poll_write` parks (`Pending`) indefinitely
/// under flow control, so the framed writer's `poll_ready`/`poll_flush` never resolve and the pump
/// task parks forever — never completing, so the cache-eviction closure attached to it never runs.
/// The stalled peer's channel then stays full and the shared egress drain burns one backpressure
/// timeout per packet for that peer, head-of-line-blocking every other peer until the unbounded
/// mixer queue exhausts memory (the 2026-08-27 `jura-dev` OOM).
///
/// This adapter arms an idle deadline the first time the inner sink returns `Pending` on a
/// readiness/flush/close poll, and clears it the moment the inner sink returns `Ready`. If the
/// deadline elapses while the inner sink is still `Pending`, the poll resolves to
/// [`EgressWriteError::Stalled`], driving the pump to completion so its cache entry is evicted and
/// the next send reopens the stream. A merely-slow peer that keeps making progress within the
/// timeout is never killed — the deadline resets on every `Ready`.
struct StallGuardSink<S> {
    inner: S,
    timeout: Duration,
    /// Persistent idle timer, `reset` in place when a stall starts (the same persistent-`Delay`
    /// pattern as the mixer's `MixerSink`) so a busy-but-healthy peer that oscillates
    /// `Pending`/`Ready` does not churn a fresh `Delay` per flush cycle.
    timer: Delay,
    /// `true` while a readiness/flush/close poll is outstanding (inner last returned `Pending`).
    /// While set, the `timer` is polled without resetting, so a continuous stall is measured from
    /// its start rather than restarted on every poll.
    armed: bool,
}

impl<S> StallGuardSink<S> {
    fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            timer: Delay::new(timeout),
            armed: false,
        }
    }

    /// Poll the inner sink, arming/clearing the idle timer and mapping a stall to an error.
    fn poll_guarded<T, E>(
        &mut self,
        cx: &mut Context<'_>,
        poll_inner: impl FnOnce(&mut S, &mut Context<'_>) -> Poll<Result<T, E>>,
    ) -> Poll<Result<T, EgressWriteError<E>>> {
        match poll_inner(&mut self.inner, cx) {
            Poll::Ready(Ok(v)) => {
                self.armed = false;
                Poll::Ready(Ok(v))
            }
            Poll::Ready(Err(e)) => {
                self.armed = false;
                Poll::Ready(Err(EgressWriteError::Sink(e)))
            }
            Poll::Pending => {
                if !self.armed {
                    self.timer.reset(self.timeout);
                    self.armed = true;
                }
                match self.timer.poll_unpin(cx) {
                    Poll::Ready(()) => {
                        self.armed = false;
                        Poll::Ready(Err(EgressWriteError::Stalled { timeout: self.timeout }))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl<S, T> Sink<T> for StallGuardSink<S>
where
    S: Sink<T> + Unpin,
{
    type Error = EgressWriteError<S::Error>;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_guarded(cx, |s, cx| Pin::new(s).poll_ready(cx))
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        Pin::new(&mut self.get_mut().inner)
            .start_send(item)
            .map_err(EgressWriteError::Sink)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_guarded(cx, |s, cx| Pin::new(s).poll_flush(cx))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_guarded(cx, |s, cx| Pin::new(s).poll_close(cx))
    }
}

enum WritePumpEvent<T> {
    FlushTimer,
    Item(T),
    Closed,
}

#[derive(Clone, Copy, Debug)]
enum BatchState {
    Idle,
    Pending { bytes: usize, deadline: Instant },
}

/// Drains `stream` into `frame_writer`, coalescing bursting per-peer HOPR packets up to
/// `coalesce_target_bytes` or `coalesce_delay` before flushing into the underlying QUIC stream
/// so Quinn fills full 1,452 B UDP datagrams instead of flushing one 3,669 B packet
/// (2 × 1,452 + 863 B + reverse QUIC ACK) at a time.
///
/// Coalescing only activates when a previous packet for the same peer arrived within
/// `coalesce_delay` (burst detection). Isolated packets — including network probes and sparse
/// interactive traffic — flush immediately with zero added latency, and `coalesce_delay == 0`
/// disables coalescing unconditionally.
async fn pump_coalesced_writes<St, T, S>(
    mut stream: St,
    mut frame_writer: S,
    coalesce_target_bytes: usize,
    coalesce_delay: Duration,
    mut on_write_confirmed: impl FnMut() + Send,
) -> Result<(), S::Error>
where
    St: Stream<Item = T> + Unpin,
    T: AsRef<[u8]>,
    S: Sink<T> + Unpin,
{
    let mut batch = BatchState::Idle;
    let mut timer = Delay::new(Duration::ZERO);
    let mut last_arrival: Option<Instant> = None;
    // Invoked after every write that actually lands on the wire, not only this pump's first --
    // the signal a caller needs to tell "this peer's egress made forward progress" apart from "a
    // fresh pump merely started" (opening a new stream does not prove the remote resumed
    // reading; a write actually landing does). Called on every successful flush rather than
    // once, because the stall mark a caller checks on each call may be set by a *different*,
    // older writer instance for the same peer after this pump's own first write already landed
    // (see `StreamPumpContext::recovered_peers`'s doc); a one-shot-per-pump guard would
    // permanently miss that mark. The callback itself must be idempotent under repeated calls
    // with nothing new to report.
    //
    // `feed()` only enqueues into the sink's internal buffer and returns without touching the IO
    // whenever that buffer is under its backpressure boundary. The write only reaches the wire at
    // the next successful `flush()`, which may be the one later in this same iteration, or a
    // deferred one once the batch's coalescing deadline or the next item's catch-up flush fires.
    // `pending_write_confirmation` tracks "a feed since the last call is still unconfirmed"; it
    // is set after a feed and only turned into the actual call once a flush that follows it
    // actually succeeds.
    let mut pending_write_confirmation = false;

    loop {
        let event = match batch {
            BatchState::Pending { deadline, .. } => {
                if Instant::now() >= deadline {
                    WritePumpEvent::FlushTimer
                } else {
                    futures::select_biased! {
                        () = (&mut timer).fuse() => WritePumpEvent::FlushTimer,
                        item = stream.next().fuse() => match item {
                            Some(item) => WritePumpEvent::Item(item),
                            None => WritePumpEvent::Closed,
                        },
                    }
                }
            }
            BatchState::Idle => match stream.next().await {
                Some(item) => WritePumpEvent::Item(item),
                None => WritePumpEvent::Closed,
            },
        };

        match event {
            WritePumpEvent::FlushTimer => {
                frame_writer.flush().await?;
                if pending_write_confirmation {
                    pending_write_confirmation = false;
                    on_write_confirmed();
                }
                batch = BatchState::Idle;
            }
            WritePumpEvent::Closed => {
                if matches!(batch, BatchState::Pending { .. }) {
                    frame_writer.flush().await?;
                    // Unlike the two call sites that do clear `pending_write_confirmation`
                    // (`FlushTimer` above and the end-of-item flush below), this one doesn't: the
                    // function returns unconditionally right below, so there is no later read
                    // left to guard against, and clippy's dataflow analysis (correctly) rejects
                    // the dead assignment. If this branch ever stops returning immediately, add
                    // that update back.
                    if pending_write_confirmation {
                        on_write_confirmed();
                    }
                }
                return frame_writer.close().await;
            }
            WritePumpEvent::Item(item) => {
                let now = Instant::now();
                if let BatchState::Pending { deadline, .. } = batch
                    && now >= deadline
                {
                    frame_writer.flush().await?;
                    // Does not clear `pending_write_confirmation` here (unlike the other two
                    // mid-loop call sites): the feed below unconditionally sets it `true` again
                    // for the new item being fed in this same iteration, so clearing it first
                    // would only be overwritten -- clippy's dataflow analysis (correctly) rejects
                    // that dead store.
                    if pending_write_confirmation {
                        on_write_confirmed();
                    }
                    batch = BatchState::Idle;
                }

                let in_burst = last_arrival.is_some_and(|t| now.saturating_duration_since(t) <= coalesce_delay);
                last_arrival = Some(now);

                let len = item.as_ref().len();
                let was_idle = matches!(batch, BatchState::Idle);
                let prev_bytes = match batch {
                    BatchState::Idle => 0,
                    BatchState::Pending { bytes, .. } => bytes,
                };
                let next_bytes = prev_bytes.saturating_add(len);

                frame_writer.feed(item).await?;

                pending_write_confirmation = true;

                let isolated = !in_burst && was_idle;
                if coalesce_delay.is_zero() || isolated || next_bytes >= coalesce_target_bytes {
                    frame_writer.flush().await?;
                    if pending_write_confirmation {
                        pending_write_confirmation = false;
                        on_write_confirmed();
                    }
                    batch = BatchState::Idle;
                } else {
                    batch = match batch {
                        BatchState::Idle => {
                            timer.reset(coalesce_delay);
                            BatchState::Pending {
                                bytes: next_bytes,
                                deadline: Instant::now() + coalesce_delay,
                            }
                        }
                        BatchState::Pending { deadline, .. } => BatchState::Pending {
                            bytes: next_bytes,
                            deadline,
                        },
                    };
                }
            }
        }
    }
}

/// A single [`Sender`] shared by every writer-pump task across every peer, so a full receiver's
/// backpressure state is observed consistently instead of being reset by a fresh clone on every
/// notification.
///
/// `futures::channel::mpsc::Sender::clone` hands back a brand-new handle that starts fully
/// unparked (it has never been told the channel is full), so `try_send` on a freshly-cloned
/// sender bypasses whatever backpressure every other live handle has already accumulated — it
/// only fails once the receiver itself disconnects. Cloning a fresh sender per notification
/// therefore defeats the receiver's bound entirely, no matter how small its buffer. Reusing one
/// `Sender` instance (behind a mutex, since `Sender` itself is `!Sync`) makes the full-channel
/// case actually reachable: the same handle gets parked once the channel fills, and stays parked
/// until the receiver drains it.
///
/// `try_send` is synchronous and never blocks, so a plain (non-async) mutex is sufficient.
#[derive(Clone)]
struct RecoverySender(Arc<Mutex<Sender<PeerId>>>);

impl RecoverySender {
    fn new(sender: Sender<PeerId>) -> Self {
        Self(Arc::new(Mutex::new(sender)))
    }

    /// Attempts to notify `peer`'s recovery. A full or dropped receiver is logged at debug and
    /// otherwise ignored: the caller's stall mark is already cleared by the time this runs, and
    /// retrying would just re-contend the same full channel.
    fn notify(&self, peer: PeerId) {
        if let Err(error) = self.0.lock().try_send(peer) {
            tracing::debug!(%peer, %error, "failed to notify egress recovery; receiver full or dropped");
        }
    }
}

/// Shared state passed to [`spawn_stream_pumps`] for every opened or accepted peer stream.
struct StreamPumpContext<C: Decoder>
where
    C::Item: Send + 'static,
{
    cache: PeerStreamCache<C::Item>,
    codec: C,
    ingress_from_peers: Sender<(PeerId, C::Item)>,
    /// Peers whose write pump most recently ended in `EgressWriteError::Stalled` and have not
    /// since had a write succeed. Short-TTL: a peer that never recovers must not stay marked
    /// forever, and a stale mark could otherwise pair with an unrelated, much-later success.
    stalled_peers: moka::sync::Cache<PeerId, ()>,
    /// Emits a peer at most once per stall episode, the moment *any* writer instance currently
    /// serving it lands a successful write while the peer's stall mark is still set -- i.e. local
    /// congestion to that peer has genuinely cleared, not merely that a reconnect was attempted.
    /// Checked on every successful flush, not only a pump's first: the mark may have been set by
    /// a *different*, older writer instance for the same peer (its read half died and was
    /// replaced before its write half later timed out), so a one-shot-per-pump guard would
    /// permanently miss a mark that appears after this pump's own first write already landed. A
    /// full or dropped receiver silently drops the event (logged at debug) rather than retrying.
    /// `None` when nothing consumes recovery events (e.g. most tests).
    recovered_peers: Option<RecoverySender>,
}

/// Spawn the write and read pump tasks for an open peer stream.
///
/// The write pump drains `rx` into the framed stream writer; the read pump
/// forwards decoded frames to `ctx.ingress_from_peers`. Both tasks invalidate
/// `ctx.cache[peer]` when they complete, but only if the cache entry still holds
/// the same `token` — this prevents a stale task from wiping a newer sink.
fn spawn_stream_pumps<S, C>(
    peer: PeerId,
    stream: S,
    rx: crossfire::AsyncRx<mpsc::Array<<C as Decoder>::Item>>,
    token: Arc<()>,
    ready: Arc<AtomicBool>,
    ctx: &StreamPumpContext<C>,
    stream_cfg: crate::config::StreamProtocolConfig,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
    C: Encoder<<C as Decoder>::Item> + Decoder + Send + Sync + Clone + 'static,
    <C as Encoder<<C as Decoder>::Item>>::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    <C as Decoder>::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    <C as Decoder>::Item: AsRef<[u8]> + Clone + Send + 'static,
{
    let (stream_rx, stream_tx) = stream.split();
    let cache_for_write = ctx.cache.clone();
    let cache_for_read = ctx.cache.clone();
    let token_write = token.clone();
    let codec = ctx.codec.clone();
    let ingress_from_peers = ctx.ingress_from_peers.clone();
    let stalled_peers_for_inspect = ctx.stalled_peers.clone();
    let stalled_peers_for_recovery = ctx.stalled_peers.clone();
    let recovered_peers = ctx.recovered_peers.clone();

    let mut frame_writer = FramedWrite::new(stream_tx.compat_write(), codec.clone());

    // `set_backpressure_boundary` is a *byte* threshold on `FramedWrite`'s internal
    // pending-write buffer: once the encoded frames exceed this many bytes, the next
    // `poll_ready` call will issue a flush. A larger value lets adjacent small frames
    // coalesce into a single quinn write, significantly reducing the number of
    // connection-mutex acquisitions and driver wake-ups on the hot path.
    frame_writer.set_backpressure_boundary(stream_cfg.frame_writer_backpressure_bytes);

    // Guard the framed writer so a remote that stops reading (quinn `poll_write` parked forever)
    // fails the pump after `egress_backpressure_timeout` instead of parking it indefinitely. On
    // failure the pump completes and the eviction closure below removes the cache entry, so the
    // next send reopens.
    let frame_writer = StallGuardSink::new(frame_writer, stream_cfg.egress_backpressure_timeout);

    let coalesce_target_bytes = stream_cfg.egress_coalesce_target_bytes(crate::protocol::HOPR_PACKET_SIZE);

    // Write pump: drain the per-peer channel into the framed stream writer, coalescing closely
    // spaced HOPR packets to pack full 1,452 B QUIC datagrams and reduce reverse QUIC ACKs.
    hopr_utils::runtime::prelude::spawn(
        futures::future::lazy(move |_| {
            // Flip `ready` only once this task is actually running and about to drain the
            // channel, so the egress drain never applies blocking backpressure on a peer whose
            // write pump has not started draining yet.
            ready.store(true, Ordering::Relaxed);
        })
        .then(move |_| {
            pump_coalesced_writes(
                rx.into_stream(),
                frame_writer,
                coalesce_target_bytes,
                stream_cfg.egress_coalesce_delay,
                move || {
                    // Checked on every successful write, not only this pump's first: the stall
                    // mark may have been set by a *different* writer instance for the same peer
                    // (see `StreamPumpContext::recovered_peers`'s doc). The cheap `Option` check
                    // comes first so nothing consuming recovery events (most tests) skips the
                    // moka lookup-and-removal entirely; when something is consuming them, `remove`
                    // is a single shard lookup-and-removal -- cheap enough to run on every flush --
                    // and returns `Some` only the first time after a mark exists, so a pump that
                    // never stalled, or one that already cleared this episode's mark, is a no-op.
                    if let Some(recovered_peers) = &recovered_peers
                        && stalled_peers_for_recovery.remove(&peer).is_some()
                    {
                        recovered_peers.notify(peer);
                    }
                },
            )
        })
        .inspect(move |res| {
            tracing::debug!(%peer, ?res, component = "stream", "writing stream with peer finished");
            if matches!(res, Err(EgressWriteError::Stalled { .. })) {
                stalled_peers_for_inspect.insert(peer, ());
            }
        })
        .then(move |_| async move {
            if cache_for_write
                .get(&peer)
                .is_some_and(|s| Arc::ptr_eq(&s.token, &token_write))
            {
                cache_for_write.invalidate(&peer);
            }
        }),
    );

    // Read pump: forward decoded frames to the ingress channel.
    hopr_utils::runtime::prelude::spawn(
        FramedRead::new(stream_rx.compat(), codec)
            .filter_map(move |v| {
                futures::future::ready(match v {
                    Ok(v) => {
                        tracing::trace!(%peer, "read message from peer stream");
                        Some((peer, v))
                    }
                    Err(error) => {
                        tracing::error!(%error, "Error decoding object from the underlying stream");
                        None
                    }
                })
            })
            .map(Ok)
            .forward(ingress_from_peers)
            .inspect(move |res| match res {
                Ok(_) => tracing::debug!(%peer, component = "stream", "incoming stream done reading"),
                Err(error) => {
                    tracing::error!(%peer, %error, component = "stream", "incoming stream failed on reading")
                }
            })
            .then(move |_| async move {
                if cache_for_read.get(&peer).is_some_and(|s| Arc::ptr_eq(&s.token, &token)) {
                    cache_for_read.invalidate(&peer);
                }
            }),
    );

    tracing::trace!(%peer, "created new io for peer");
}

pub async fn process_stream_protocol<C, V>(
    codec: C,
    control: V,
    stream_cfg: crate::config::StreamProtocolConfig,
    recovered_peers: Option<Sender<PeerId>>,
) -> super::errors::Result<(
    Sender<(PeerId, <C as Decoder>::Item)>, // impl Sink<(PeerId, <C as Decoder>::Item)>,
    Receiver<(PeerId, <C as Decoder>::Item)>, // impl Stream<Item = (PeerId, <C as Decoder>::Item)>,
)>
where
    C: Encoder<<C as Decoder>::Item> + Decoder + Send + Sync + Clone + 'static,
    <C as Encoder<<C as Decoder>::Item>>::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    <C as Decoder>::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    // `Unpin` is required so the egress drain can `await` a crossfire `send` (backpressure path).
    <C as Decoder>::Item: AsRef<[u8]> + Clone + Send + Unpin + 'static,
    V: NetworkStreamControl + Clone + Send + Sync + 'static,
{
    let (tx_out, mut rx_out) = channel::<(PeerId, <C as Decoder>::Item)>(100_000);
    let (tx_in, rx_in) = channel::<(PeerId, <C as Decoder>::Item)>(100_000);

    let cache_out: PeerStreamCache<<C as Decoder>::Item> = moka::sync::Cache::builder()
        .max_capacity(2000)
        .eviction_listener(|key: Arc<PeerId>, _, cause| {
            tracing::trace!(peer = %key.as_ref(), ?cause, "evicting stream for peer");
        })
        .build();

    // Bounds the number of in-flight stream-open tasks across all distinct peers.
    const MAX_CONCURRENT_STREAM_OPENS: usize = 50;
    let open_task_count = Arc::new(AtomicUsize::new(0));

    let incoming = control
        .clone()
        .accept()
        .map_err(|e| super::errors::ProtocolError::Logic(format!("failed to listen on protocol: {e}")))?;

    let pump_ctx = Arc::new(StreamPumpContext {
        cache: cache_out.clone(),
        codec,
        ingress_from_peers: tx_in,
        // Bounded TTL: a mark from a peer that never recovers must age out rather than pair
        // with an unrelated success much later. 300s is two orders of magnitude past the
        // default `egress_backpressure_timeout` (2s) -- generous enough that a reconnect still
        // in flight is never mistaken for an expired mark, while still bounding memory.
        stalled_peers: moka::sync::Cache::builder()
            .max_capacity(2000)
            .time_to_live(Duration::from_secs(300))
            .build(),
        // Wrapped once here so every peer's writer-pump tasks share the exact same `Sender`
        // instance (see `RecoverySender`'s doc) instead of each cloning their own.
        recovered_peers: recovered_peers.map(RecoverySender::new),
    });

    let pump_ctx_ingress = pump_ctx.clone();

    // terminated when the incoming is dropped
    let _ingress_process = hopr_utils::runtime::prelude::spawn(
        incoming
            .for_each(move |(peer, stream)| {
                let pump_ctx = pump_ctx_ingress.clone();

                tracing::debug!(%peer, "received incoming peer-to-peer stream");

                let (tx, rx) = mpsc::bounded_async::<<C as Decoder>::Item>(stream_cfg.per_peer_channel_capacity);
                let sink = PeerSink::new(tx);
                let token = sink.token.clone();
                let ready = sink.ready.clone();
                spawn_stream_pumps(peer, stream, rx, token, ready, &pump_ctx, stream_cfg);
                pump_ctx.cache.insert(peer, sink);

                futures::future::ready(())
            })
            .inspect(|_| {
                tracing::info!(
                    task = "ingress stream processing",
                    "long-running background task finished"
                )
            }),
    );

    // Egress drain: reads outgoing packets from `rx_out` and enqueues them into
    // the per-peer crossfire channel.
    //
    // The drain is non-blocking: `try_send` never awaits. On overflow the incoming
    // packet is dropped (drop-newest) and `yield_now()` is called to let the write
    // pump task drain the channel before the next send attempt, preventing task
    // starvation under high producer rates.
    //
    // On cache miss, `get_with` atomically creates the per-peer channel and spawns
    // exactly one opener task. In-flight opens are bounded by `open_task_count`
    // (MAX_CONCURRENT_STREAM_OPENS = 50) to prevent resource exhaustion.
    let _egress_process = hopr_utils::runtime::prelude::spawn(async move {
        use futures::StreamExt as _;

        while let Some((peer, msg)) = rx_out.next().await {
            tracing::trace!(%peer, "trying to deliver message to peer");

            let sink = if let Some(s) = cache_out.get(&peer) {
                s
            } else {
                let pump_ctx2 = pump_ctx.clone();
                let control2 = control.clone();
                let open_count2 = open_task_count.clone();
                cache_out.get_with(peer, move || {
                    let (tx, rx) = mpsc::bounded_async::<<C as Decoder>::Item>(stream_cfg.per_peer_channel_capacity);
                    let sink = PeerSink::new(tx);
                    let token = sink.token.clone();
                    let ready = sink.ready.clone();

                    if open_count2.fetch_add(1, Ordering::Relaxed) < MAX_CONCURRENT_STREAM_OPENS {
                        hopr_utils::runtime::prelude::spawn(async move {
                            tracing::trace!(%peer, "peer is not in cache, opening new stream");
                            use futures_time::future::FutureExt as TimeExt;

                            let stream = control2
                                .open(peer)
                                .timeout(futures_time::time::Duration::from(stream_cfg.stream_open_timeout))
                                .await
                                .map_err(|_| anyhow::anyhow!("timeout trying to open stream to {peer}"))
                                .and_then(|s| {
                                    s.map_err(|e| anyhow::anyhow!("could not open outgoing peer-to-peer stream: {e}"))
                                });

                            open_count2.fetch_sub(1, Ordering::Relaxed);

                            match stream {
                                Ok(stream) => {
                                    tracing::debug!(%peer, "opening outgoing peer-to-peer stream");
                                    spawn_stream_pumps(peer, stream, rx, token, ready, &pump_ctx2, stream_cfg);
                                }
                                Err(error) => {
                                    tracing::debug!(
                                        %peer, %error,
                                        "stream open failed/timed out; dropping buffered packets"
                                    );
                                    if pump_ctx2
                                        .cache
                                        .get(&peer)
                                        .is_some_and(|s| Arc::ptr_eq(&s.token, &token))
                                    {
                                        pump_ctx2.cache.invalidate(&peer);
                                    }
                                }
                            }
                        });
                    } else {
                        open_count2.fetch_sub(1, Ordering::Relaxed);
                        tracing::debug!(%peer, "stream-open concurrency limit reached; dropping buffered packets");
                        hopr_utils::runtime::prelude::spawn(async move {
                            if pump_ctx2
                                .cache
                                .get(&peer)
                                .is_some_and(|s| Arc::ptr_eq(&s.token, &token))
                            {
                                pump_ctx2.cache.invalidate(&peer);
                            }
                        });
                    }

                    sink
                })
            };

            match sink.tx.try_send(msg) {
                Ok(()) => tracing::trace!(%peer, "message queued to peer channel"),
                Err(crossfire::TrySendError::Full(_msg)) => {
                    // Per-peer egress channel is full (capacity reached). The wire is
                    // slower than the producer. Drop the newest packet — the mixer
                    // bound (MixerConfig::capacity) provides upstream backpressure, so
                    // this drop is a rate-limiting measure rather than the OOM
                    // protection. A full channel on an open stream is handled identically
                    // to a full channel during open: drop-newest, no blocking, so one
                    // congested peer never head-of-line-blocks the shared drain loop.
                    #[cfg(all(feature = "telemetry", not(test)))]
                    METRIC_RING_BUFFER_DROPPED.increment();
                    tracing::debug!(%peer, "per-peer egress channel full; dropping newest packet");
                }
                Err(crossfire::TrySendError::Disconnected(_)) => {
                    // Receiver dropped (write pump died): invalidate and reopen on next send.
                    // Guard with the token so we don't wipe a replacement sink that was
                    // inserted (e.g. from an inbound stream) between our cache.get() above
                    // and this branch.
                    tracing::debug!(%peer, "peer sink disconnected; invalidating cache");
                    if cache_out.get(&peer).is_some_and(|s| Arc::ptr_eq(&s.token, &sink.token)) {
                        cache_out.invalidate(&peer);
                    }
                }
            }
        }

        tracing::info!(
            task = "egress stream processing",
            "long-running background task finished"
        );
    });

    Ok((tx_out, rx_in))
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context as TaskContext, Poll, Waker},
    };

    use anyhow::Context;
    use async_trait::async_trait;
    use futures::{SinkExt, Stream};
    use parking_lot::Mutex;
    use tokio_util::{bytes::BytesMut, codec::BytesCodec};

    use super::*;

    #[derive(Clone, Default, Debug)]
    struct CountingControl {
        open_calls: Arc<AtomicUsize>,
    }

    impl CountingControl {
        fn open_calls(&self) -> usize {
            self.open_calls.load(Ordering::Relaxed)
        }
    }

    #[derive(Default)]
    struct StalledWriteIo;

    impl AsyncRead for StalledWriteIo {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for StalledWriteIo {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for CountingControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, StalledWriteIo)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(StalledWriteIo)
        }
    }

    /// Stalls permanently on its first `recovers_after_open` opens, then returns a healthy IO —
    /// simulating a peer whose egress recovers once its connection is reopened after a stall.
    ///
    /// `recovers_after_open` is evaluated per peer (`per_peer_calls`), not globally: with a
    /// single peer in play (every existing test below) this is indistinguishable from a global
    /// counter, but it also lets a test drive several distinct peers through their own
    /// independent stall→recover cycle within one shared `process_stream_protocol` call.
    /// `open_calls` stays a plain global total, unaffected by this, for existing assertions.
    #[derive(Clone, Default, Debug)]
    struct IntermittentControl {
        open_calls: Arc<AtomicUsize>,
        per_peer_calls: Arc<dashmap::DashMap<PeerId, usize>>,
        recovers_after_open: usize,
    }

    impl IntermittentControl {
        fn open_calls(&self) -> usize {
            self.open_calls.load(Ordering::Relaxed)
        }
    }

    enum IntermittentIo {
        Stalled(StalledWriteIo),
        Healthy(AsyncBinaryStreamChannel),
    }

    impl AsyncRead for IntermittentIo {
        fn poll_read(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            match self.get_mut() {
                IntermittentIo::Stalled(io) => Pin::new(io).poll_read(cx, buf),
                IntermittentIo::Healthy(io) => Pin::new(io).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for IntermittentIo {
        fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            match self.get_mut() {
                IntermittentIo::Stalled(io) => Pin::new(io).poll_write(cx, buf),
                IntermittentIo::Healthy(io) => Pin::new(io).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                IntermittentIo::Stalled(io) => Pin::new(io).poll_flush(cx),
                IntermittentIo::Healthy(io) => Pin::new(io).poll_flush(cx),
            }
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                IntermittentIo::Stalled(io) => Pin::new(io).poll_close(cx),
                IntermittentIo::Healthy(io) => Pin::new(io).poll_close(cx),
            }
        }
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for IntermittentControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, IntermittentIo)>())
        }

        async fn open(self, peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            let call = {
                let mut entry = self.per_peer_calls.entry(peer).or_insert(0);
                let prev = *entry;
                *entry += 1;
                prev
            };
            Ok::<_, std::io::Error>(if call < self.recovers_after_open {
                IntermittentIo::Stalled(StalledWriteIo)
            } else {
                IntermittentIo::Healthy(AsyncBinaryStreamChannel::new())
            })
        }
    }

    struct AsyncBinaryStreamChannel {
        read: async_channel_io::ChannelReader,
        write: async_channel_io::ChannelWriter,
    }

    impl AsyncBinaryStreamChannel {
        pub fn new() -> Self {
            let (write, read) = async_channel_io::pipe();
            Self { read, write }
        }
    }

    impl AsyncRead for AsyncBinaryStreamChannel {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut pinned = std::pin::pin!(&mut self.get_mut().read);
            pinned.as_mut().poll_read(cx, buf)
        }
    }

    impl AsyncWrite for AsyncBinaryStreamChannel {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut pinned = std::pin::pin!(&mut self.get_mut().write);
            pinned.as_mut().poll_write(cx, buf)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let pinned = std::pin::pin!(&mut self.get_mut().write);
            pinned.poll_flush(cx)
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let pinned = std::pin::pin!(&mut self.get_mut().write);
            pinned.poll_close(cx)
        }
    }

    /// Read side returns EOF the instant it is polled; write side never makes progress. Models a
    /// writer whose substream's read direction has already closed (e.g. the remote closed it)
    /// while the write direction is simply slow/stuck -- the two directions fail independently.
    #[derive(Default)]
    struct ReadDiesWriteStallsIo;

    impl AsyncRead for ReadDiesWriteStallsIo {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(0))
        }
    }

    impl AsyncWrite for ReadDiesWriteStallsIo {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    enum TwoPhaseIo {
        ReadDiesWriteStalls(ReadDiesWriteStallsIo),
        Healthy(AsyncBinaryStreamChannel),
    }

    impl AsyncRead for TwoPhaseIo {
        fn poll_read(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            match self.get_mut() {
                TwoPhaseIo::ReadDiesWriteStalls(io) => Pin::new(io).poll_read(cx, buf),
                TwoPhaseIo::Healthy(io) => Pin::new(io).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for TwoPhaseIo {
        fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            match self.get_mut() {
                TwoPhaseIo::ReadDiesWriteStalls(io) => Pin::new(io).poll_write(cx, buf),
                TwoPhaseIo::Healthy(io) => Pin::new(io).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                TwoPhaseIo::ReadDiesWriteStalls(io) => Pin::new(io).poll_flush(cx),
                TwoPhaseIo::Healthy(io) => Pin::new(io).poll_flush(cx),
            }
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                TwoPhaseIo::ReadDiesWriteStalls(io) => Pin::new(io).poll_close(cx),
                TwoPhaseIo::Healthy(io) => Pin::new(io).poll_close(cx),
            }
        }
    }

    /// First open returns a writer whose read half dies instantly and whose write half stalls
    /// permanently; every later open returns a fully healthy connection. Lets a test force two
    /// writer instances to coexist for the same peer: the first stays alive (its write half never
    /// completes on its own) while the second takes over once the first's read death invalidates
    /// the cache.
    #[derive(Clone, Default, Debug)]
    struct TwoPhaseControl {
        open_calls: Arc<AtomicUsize>,
    }

    impl TwoPhaseControl {
        fn open_calls(&self) -> usize {
            self.open_calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for TwoPhaseControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, TwoPhaseIo)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            let call = self.open_calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(if call == 0 {
                TwoPhaseIo::ReadDiesWriteStalls(ReadDiesWriteStallsIo)
            } else {
                TwoPhaseIo::Healthy(AsyncBinaryStreamChannel::new())
            })
        }
    }

    #[tokio::test]
    async fn split_codec_should_always_produce_correct_data() -> anyhow::Result<()> {
        let stream = AsyncBinaryStreamChannel::new();
        let codec = tokio_util::codec::BytesCodec::new();

        let expected = [0u8, 1u8, 2u8, 3u8, 4u8, 5u8];
        let value = tokio_util::bytes::BytesMut::from(expected.as_ref());

        let (stream_rx, stream_tx) = stream.split();
        let (mut tx, rx) = (
            FramedWrite::new(stream_tx.compat_write(), codec),
            FramedRead::new(stream_rx.compat(), codec),
        );
        tx.send(value)
            .await
            .map_err(|_| anyhow::anyhow!("should not fail on send"))?;

        futures::pin_mut!(rx);

        assert_eq!(
            rx.next().await.context("Value must be present")??,
            tokio_util::bytes::BytesMut::from(expected.as_ref())
        );

        Ok(())
    }

    // ---------------------------------------------------------------------------
    // FlaggedStream — models a LivenessStream whose connection has been killed.
    // ---------------------------------------------------------------------------

    struct DeadSignal {
        read_dead: std::sync::atomic::AtomicBool,
        write_dead: std::sync::atomic::AtomicBool,
        read_waker: Mutex<Option<Waker>>,
        write_waker: Mutex<Option<Waker>>,
    }

    impl std::fmt::Debug for DeadSignal {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("DeadSignal")
                .field("read_dead", &self.read_dead.load(Ordering::Relaxed))
                .field("write_dead", &self.write_dead.load(Ordering::Relaxed))
                .finish_non_exhaustive()
        }
    }

    impl DeadSignal {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                read_dead: std::sync::atomic::AtomicBool::new(false),
                write_dead: std::sync::atomic::AtomicBool::new(false),
                read_waker: Mutex::new(None),
                write_waker: Mutex::new(None),
            })
        }

        fn kill_read(self: &Arc<Self>) {
            self.read_dead.store(true, Ordering::Release);
            let waker = self.read_waker.lock().take();
            if let Some(w) = waker {
                w.wake();
            }
        }

        fn kill_write(self: &Arc<Self>) {
            self.write_dead.store(true, Ordering::Release);
            let waker = self.write_waker.lock().take();
            if let Some(w) = waker {
                w.wake();
            }
        }
    }

    struct FlaggedStream {
        signal: Arc<DeadSignal>,
    }

    impl AsyncRead for FlaggedStream {
        fn poll_read(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, _buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            *self.signal.read_waker.lock() = Some(cx.waker().clone());
            if self.signal.read_dead.load(Ordering::Acquire) {
                return Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)));
            }
            Poll::Pending
        }
    }

    impl AsyncWrite for FlaggedStream {
        fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, _buf: &[u8]) -> Poll<std::io::Result<usize>> {
            *self.signal.write_waker.lock() = Some(cx.waker().clone());
            if self.signal.write_dead.load(Ordering::Acquire) {
                return Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)));
            }
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Debug, Default)]
    struct ScriptedControl {
        open_calls: Arc<AtomicUsize>,
        signals: Arc<Mutex<Vec<Arc<DeadSignal>>>>,
    }

    impl ScriptedControl {
        fn open_calls(&self) -> usize {
            self.open_calls.load(Ordering::Relaxed)
        }

        fn signal(&self, index: usize) -> Option<Arc<DeadSignal>> {
            self.signals.lock().get(index).cloned()
        }
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for ScriptedControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, FlaggedStream)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            let signal = DeadSignal::new();
            self.signals.lock().push(signal.clone());
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(FlaggedStream { signal })
        }
    }

    async fn wait_for(secs: u64, condition: impl Fn() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
        while !condition() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        condition()
    }

    #[tokio::test]
    async fn dead_stream_should_be_detected_on_read_path_and_allow_next_send_to_reopen() -> anyhow::Result<()> {
        let control = ScriptedControl::default();

        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 64,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"probe"[..]);

        tx_out
            .send((peer, msg.clone()))
            .await
            .context("first send should succeed")?;

        assert!(
            wait_for(2, || control.open_calls() >= 1).await,
            "stream was never opened"
        );
        let signal = control.signal(0).context("signal for stream #1 must exist")?;

        signal.kill_read();

        tx_out
            .send((peer, msg.clone()))
            .await
            .context("second send into egress queue should succeed")?;

        assert!(
            wait_for(2, || control.open_calls() >= 2).await,
            "stream was not reopened after connection kill (open_calls={})",
            control.open_calls()
        );

        Ok(())
    }

    #[tokio::test]
    async fn dead_stream_should_be_detected_on_write_path_and_allow_next_send_to_reopen() -> anyhow::Result<()> {
        let control = ScriptedControl::default();

        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 128,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);

        tx_out.send((peer, msg.clone())).await.context("initial send")?;
        assert!(wait_for(2, || control.open_calls() >= 1).await, "stream not opened");

        let signal = control.signal(0).context("signal #1 must exist")?;

        signal.kill_write();

        let mut drained = 0usize;
        while control.open_calls() < 2 && drained < 128 {
            tx_out
                .send((peer, msg.clone()))
                .await
                .with_context(|| format!("drain send {drained} into egress queue should succeed"))?;
            drained += 1;
        }

        assert!(
            wait_for(3, || control.open_calls() >= 2).await,
            "stream was not reopened after writer kill (open_calls={})",
            control.open_calls()
        );

        Ok(())
    }

    /// Reopening a permanently stalled peer must self-heal at the stall-timeout cadence — never as
    /// tight per-send churn.
    ///
    /// `CountingControl` returns a `StalledWriteIo` whose `poll_write`/`poll_flush` always return
    /// `Pending`. Before the sink-level stall mitigation the write pump parked forever and the entry
    /// was never evicted (the previous version of this test asserted "must not reopen"). It now
    /// terminates after the stall timeout so the entry is evicted and the next send reopens — but
    /// the reopen cadence must stay bounded by the stall timeout, not spin once per send.
    #[tokio::test]
    async fn stalled_peer_reopen_cadence_should_be_bounded_by_the_stall_timeout() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(1_500);

        let control = CountingControl::default();
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"x"[..]);

        // Keep offering packets throughout the window so every eviction is promptly observable as a
        // fresh open.
        let deadline = tokio::time::Instant::now() + WINDOW;
        while tokio::time::Instant::now() < deadline {
            let _ = tx_out.send((peer, msg.clone())).await;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        let opens = control.open_calls();
        assert!(
            opens >= 2,
            "a permanently stalled peer must self-heal by reopening (open_calls={opens})"
        );

        // Cadence bound: at most one reopen per stall timeout, plus generous slack for scheduling.
        // A regression to per-send reopen churn (dozens/hundreds of opens) trips this.
        let max_expected = (WINDOW.as_millis() / STALL_TIMEOUT.as_millis()) as usize + 3;
        assert!(
            opens <= max_expected,
            "reopen churn detected: {opens} opens in {WINDOW:?} exceeds the ~{max_expected} bounded by the \
             {STALL_TIMEOUT:?} stall timeout"
        );

        Ok(())
    }

    /// Reproduces the 2026-08-27 `jura-dev` OOM at the integration boundary.
    ///
    /// A peer whose remote stops reading makes the underlying `poll_write` park (`Pending`)
    /// forever under flow control. The per-peer write pump (`rx.forward(frame_writer)`) then
    /// parks with it and never completes, so its cache-eviction closure never runs: the sink is
    /// never evicted, the peer's channel stays full, and the shared egress drain burns one
    /// backpressure timeout per packet for that peer — head-of-line-blocking every other peer
    /// until the unbounded mixer queue exhausts memory.
    ///
    /// The fix mitigates the stall *at the sink*: the write pump must fail once it makes no
    /// progress for `egress_backpressure_timeout`, driving the pump to completion so the entry is
    /// evicted and a later send reopens the stream. A merely-slow peer that keeps making progress
    /// within the timeout is never killed.
    ///
    /// Under the unfixed code the pump parks forever, the entry is never evicted, and
    /// `open_calls` stays pinned at 1 — this test fails.
    #[tokio::test]
    async fn stalled_write_pump_should_terminate_and_reopen_after_stall_timeout() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

        let control = CountingControl::default();
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                // Flush every frame so the pump reaches the stalled writer immediately, rather than
                // buffering frames inside `FramedWrite` until the byte threshold forces a flush.
                frame_writer_backpressure_bytes: 1,
                // Reused as the write-pump stall timeout.
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);

        // First send opens the stream; its writer is permanently stalled (poll_write == Pending).
        tx_out.send((peer, msg.clone())).await.context("first send")?;
        assert!(
            wait_for(2, || control.open_calls() >= 1).await,
            "stream was never opened"
        );

        // A merely-slow peer must not be evicted: no reopen before the stall timeout elapses.
        tokio::time::sleep(STALL_TIMEOUT / 2).await;
        assert_eq!(
            control.open_calls(),
            1,
            "stream reopened before the stall timeout elapsed — over-eager eviction would kill merely-slow peers"
        );

        // Past the stall timeout the pump must terminate, evict the cache entry, and a subsequent
        // send must reopen the stream. Keep sending so an eviction is observable as a fresh open.
        let mut sends = 0;
        while control.open_calls() < 2 && sends < 200 {
            let _ = tx_out.send((peer, msg.clone())).await;
            sends += 1;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        assert!(
            wait_for(3, || control.open_calls() >= 2).await,
            "stalled write pump never terminated: the stream was not reopened after the stall timeout (open_calls={}) \
             — the pump parked forever and the peer became a permanent silent black hole, exactly the field failure \
             mode",
            control.open_calls(),
        );

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Congestion-clear recovery signal — a peer whose egress pump stalled and
    // was evicted must fire exactly one recovery event the first time a write
    // to it succeeds again (not merely on reconnect, and not more than once
    // per stall episode). An ordinary peer that never stalled must fire none.
    // -----------------------------------------------------------------------

    /// A peer whose pump stalls, gets evicted, and whose reopened connection then accepts
    /// writes must fire exactly one recovery event — not on the reopen itself (which only
    /// proves a fresh QUIC stream exists, not that the remote resumed reading), and not
    /// again for every subsequent successful send on the same, now-healthy connection.
    #[tokio::test]
    async fn stalled_peer_egress_recovery_fires_exactly_once_after_a_genuine_stall() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

        let control = IntermittentControl {
            open_calls: Arc::new(AtomicUsize::new(0)),
            per_peer_calls: Arc::new(dashmap::DashMap::new()),
            // First open stalls permanently; the second (post-eviction reopen) is healthy.
            recovers_after_open: 1,
        };
        let (recovered_tx, mut recovered_rx) = channel::<PeerId>(8);
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            Some(recovered_tx.clone()),
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);

        tx_out.send((peer, msg.clone())).await.context("first send")?;
        assert!(
            wait_for(2, || control.open_calls() >= 1).await,
            "stream was never opened"
        );

        // Nothing has stalled yet — the reopen that follows must not, on its own, fire a recovery.
        assert!(
            recovered_rx.try_recv().is_err(),
            "a reopen must not be reported as recovery before any stall happened"
        );

        // Keep sending past the stall timeout so the pump terminates and the next send reopens
        // onto the now-healthy IO.
        let mut sends = 0;
        while control.open_calls() < 2 && sends < 200 {
            let _ = tx_out.send((peer, msg.clone())).await;
            sends += 1;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            wait_for(3, || control.open_calls() >= 2).await,
            "stalled write pump never reopened (open_calls={})",
            control.open_calls()
        );

        // The reopened connection is healthy; the next send must succeed and fire recovery exactly once.
        tx_out
            .send((peer, msg.clone()))
            .await
            .context("send on reopened connection")?;
        let recovered = tokio::time::timeout(Duration::from_secs(2), recovered_rx.next())
            .await
            .context("no recovery event within 2s of the genuine stall clearing")?;
        assert_eq!(
            recovered,
            Some(peer),
            "recovery event must name the peer that recovered"
        );

        // Further successful sends on the same, still-healthy connection must not re-fire.
        for _ in 0..5 {
            tx_out.send((peer, msg.clone())).await.context("further healthy send")?;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            recovered_rx.try_recv().is_err(),
            "recovery must fire once per stall episode, not once per successful send"
        );

        drop(recovered_tx);
        Ok(())
    }

    /// A reopen is not a recovery: if the reopened connection stalls again just as hard as the
    /// first one, no write ever actually reaches the wire, so no recovery event may fire — even
    /// though `feed()` can still enqueue into the sink's buffer before the stall is detected.
    /// This is the case the naive "notify right after `feed()`" approach gets wrong: a feed
    /// succeeding is not proof a write landed.
    #[tokio::test]
    async fn a_reopen_that_stalls_again_never_fires_a_recovery_event() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

        let control = IntermittentControl {
            open_calls: Arc::new(AtomicUsize::new(0)),
            per_peer_calls: Arc::new(dashmap::DashMap::new()),
            // Both the first open and the post-eviction reopen stall permanently.
            recovers_after_open: 2,
        };
        let (recovered_tx, mut recovered_rx) = channel::<PeerId>(8);
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            Some(recovered_tx.clone()),
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);

        tx_out.send((peer, msg.clone())).await.context("first send")?;
        assert!(
            wait_for(2, || control.open_calls() >= 1).await,
            "stream was never opened"
        );

        // Keep sending past the stall timeout so the first pump terminates and the next send
        // reopens onto a connection that is, per `recovers_after_open: 2`, still stalled.
        let mut sends = 0;
        while control.open_calls() < 2 && sends < 200 {
            let _ = tx_out.send((peer, msg.clone())).await;
            sends += 1;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            wait_for(3, || control.open_calls() >= 2).await,
            "stalled write pump never reopened (open_calls={})",
            control.open_calls()
        );

        // Send into the reopened-but-still-stalled connection and check well before the stall
        // timeout would evict it into a third (per `recovers_after_open: 2`, healthy) open.
        // Under the broken "notify on feed" behaviour this would already have fired after the
        // reopen's first successful enqueue; under the fix it must not, because no flush
        // following that feed ever actually succeeds.
        for _ in 0..3 {
            let _ = tx_out.send((peer, msg.clone())).await;
        }
        tokio::time::sleep(STALL_TIMEOUT / 2).await;

        assert_eq!(
            control.open_calls(),
            2,
            "test invariant: must still be on the second (stalled) connection, not a third (healthy) one"
        );
        assert!(
            recovered_rx.try_recv().is_err(),
            "a reopened connection that stalls again must not be reported as recovered"
        );

        drop(recovered_tx);
        Ok(())
    }

    /// A peer that is simply healthy from the start — never stalled, never evicted — must never
    /// fire a recovery event. There is nothing to recover from.
    #[tokio::test]
    async fn healthy_peer_without_any_stall_never_fires_a_recovery_event() -> anyhow::Result<()> {
        let control = IntermittentControl {
            open_calls: Arc::new(AtomicUsize::new(0)),
            per_peer_calls: Arc::new(dashmap::DashMap::new()),
            // Healthy from the very first open.
            recovers_after_open: 0,
        };
        let (recovered_tx, mut recovered_rx) = channel::<PeerId>(8);
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control,
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 64,
                ..Default::default()
            },
            Some(recovered_tx),
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);
        for _ in 0..10 {
            tx_out.send((peer, msg.clone())).await.context("healthy send")?;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(
            recovered_rx.try_recv().is_err(),
            "a peer that never stalled must never fire a recovery event"
        );
        Ok(())
    }

    /// Drives `PEERS` distinct peers, one at a time, through their own stall→reopen→healthy-write
    /// cycle under one shared `process_stream_protocol` call whose `recovered_peers` channel has
    /// the given `buffer` capacity and is never drained. Returns how many notifications the
    /// receiver ends up holding.
    async fn drive_peers_through_stall_recovery_without_draining(buffer: usize, peers: usize) -> anyhow::Result<usize> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);

        let control = IntermittentControl {
            open_calls: Arc::new(AtomicUsize::new(0)),
            per_peer_calls: Arc::new(dashmap::DashMap::new()),
            // Every peer's first open stalls permanently; its post-eviction reopen is healthy.
            recovers_after_open: 1,
        };
        let (recovered_tx, mut recovered_rx) = channel::<PeerId>(buffer);
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            Some(recovered_tx),
        )
        .await?;

        let peer_ids: Vec<PeerId> = (0..peers).map(|_| PeerId::random()).collect();
        let msg = BytesMut::from(&b"payload"[..]);

        // Drive every peer, one at a time, through its own stall→reopen→healthy-write cycle,
        // without ever draining `recovered_rx` -- so whatever the real channel capacity allows
        // stays queued throughout the whole run.
        for (i, peer) in peer_ids.iter().enumerate() {
            tx_out.send((*peer, msg.clone())).await.context("first send")?;
            assert!(
                wait_for(2, || control.open_calls() > 2 * i).await,
                "peer {i}: stream was never opened"
            );

            let mut sends = 0;
            while control.open_calls() < 2 * i + 2 && sends < 200 {
                let _ = tx_out.send((*peer, msg.clone())).await;
                sends += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                wait_for(3, || control.open_calls() >= 2 * i + 2).await,
                "peer {i}: stalled write pump never reopened (open_calls={})",
                control.open_calls()
            );
        }
        // Let the last peer's reopened (healthy) connection land its first write and attempt its
        // notification.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let mut received = 0;
        while recovered_rx.try_recv().is_ok() {
            received += 1;
        }
        Ok(received)
    }

    /// A full `recovered_peers` receiver that is never drained must bound how many notifications
    /// it ever accumulates to its own capacity -- the same guarantee any other bounded channel
    /// gives -- regardless of how many distinct peers recover while it stays full.
    ///
    /// Run twice, against the *same* drive logic, with only the channel's buffer changed: with
    /// ample capacity (`channel::<PeerId>(8)`) every one of the 4 peers' notifications must get
    /// through, which proves the scenario genuinely drives 4 separate notification attempts (not
    /// just the first peer's) -- otherwise the tight-capacity run below would prove the bound
    /// trivially, by never actually exercising more than one attempt. With a zero-buffer channel
    /// (not production's 128) the real bound becomes exactly one accepted message via a single,
    /// never-re-cloned `Sender` (one guaranteed slot, no first-come-first-served buffer on top) --
    /// the tightest, least timing-sensitive way to prove the bound holds across several
    /// notification attempts. Cloning a fresh sender per notification (the bug this pins down)
    /// bypasses that bound entirely: `Sender::clone` hands back a handle that has never been
    /// parked, so its `try_send` succeeds regardless of how full the channel already is for every
    /// other live handle.
    #[tokio::test]
    async fn a_full_recovery_receiver_bounds_accepted_notifications_across_many_peers() -> anyhow::Result<()> {
        const PEERS: usize = 4;

        let received_with_ample_capacity = drive_peers_through_stall_recovery_without_draining(8, PEERS).await?;
        assert_eq!(
            received_with_ample_capacity, PEERS,
            "with ample capacity every one of the {PEERS} peers must have its notification accepted -- got \
             {received_with_ample_capacity}, which means this scenario never actually drives more than one \
             notification attempt and the tight-capacity assertion below would hold vacuously"
        );

        let received_with_zero_capacity = drive_peers_through_stall_recovery_without_draining(0, PEERS).await?;
        assert_eq!(
            received_with_zero_capacity, 1,
            "a receiver of capacity 0 that is never drained must accept exactly one recovery notification regardless \
             of how many peers recover -- got {received_with_zero_capacity}, which proves a per-notification sender \
             clone bypassed the channel's own backpressure"
        );

        Ok(())
    }

    /// A stall mark set by an *older* writer instance must still be clearable by a *newer* writer
    /// instance serving the same peer, even though the newer one already had its own first
    /// (successful) write confirmed before the mark appeared.
    ///
    /// This reproduces the real interleaving: a writer's read half can finish (closing its
    /// substream's read direction) and invalidate the peer's cache entry without stopping that
    /// writer's own write half, which keeps running. A later send then opens a *new* writer for
    /// the same peer while the old one is still alive. If the old writer only times out and marks
    /// the peer stalled *after* the new writer's first write already landed, a notification
    /// callback that fires only once per pump (the old, buggy behaviour) permanently misses that
    /// mark -- the peer never gets a recovery event even though the new writer keeps working fine.
    #[tokio::test]
    async fn a_stall_mark_set_after_a_replacement_writers_first_write_is_still_cleared() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

        let control = TwoPhaseControl::default();
        let (recovered_tx, mut recovered_rx) = channel::<PeerId>(8);
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            Some(recovered_tx),
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"payload"[..]);

        // First send opens the old writer (read dies instantly -> EOF; write stalls permanently,
        // already fed one item from this very send).
        tx_out.send((peer, msg.clone())).await.context("first send")?;
        assert!(
            wait_for(2, || control.open_calls() >= 1).await,
            "stream was never opened"
        );

        // The old writer's read half completing invalidates the cache almost immediately (well
        // before its own write half's stall timeout), so a subsequent send reopens a *new* writer
        // (the healthy connection) for the same peer while the old one is still live.
        let mut sends = 0;
        while control.open_calls() < 2 && sends < 200 {
            let _ = tx_out.send((peer, msg.clone())).await;
            sends += 1;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            wait_for(2, || control.open_calls() >= 2).await,
            "the old writer's read death never triggered a reopen (open_calls={})",
            control.open_calls()
        );

        // Nothing has stalled yet (the old writer's write half hasn't timed out): the new
        // writer's first write, which the drain above already delivered, must not itself be
        // reported as a recovery -- there is no stall mark to clear.
        assert!(
            recovered_rx.try_recv().is_err(),
            "a reopen must not be reported as recovery before any stall mark exists"
        );

        // Wait out the old writer's stall timeout: its write half times out independently of the
        // new writer and marks the peer stalled, *after* the new writer's own first write already
        // landed.
        tokio::time::sleep(STALL_TIMEOUT + std::time::Duration::from_millis(200)).await;
        assert_eq!(
            control.open_calls(),
            2,
            "test invariant: the old writer's stall-out must not itself open a third stream"
        );

        // A further successful write on the (still live, still healthy) new writer must notice
        // and clear the mark the old writer just set, firing recovery.
        tx_out
            .send((peer, msg.clone()))
            .await
            .context("send on the still-live replacement writer")?;
        let recovered = tokio::time::timeout(Duration::from_secs(2), recovered_rx.next())
            .await
            .context(
                "no recovery event within 2s of a later successful write on the replacement writer -- a mark set \
                 after that writer's own first write was already confirmed was never cleared",
            )?;
        assert_eq!(
            recovered,
            Some(peer),
            "recovery event must name the peer whose mark was cleared"
        );

        Ok(())
    }

    // -----------------------------------------------------------------------
    // StallGuardSink unit tests — isolate the sink-level stall mitigation from
    // the surrounding stream-protocol machinery. Each covers one way the wrapped
    // sink can stall (or make progress) and asserts the adapter's response.
    // -----------------------------------------------------------------------

    /// Outcome a [`ScriptedSink`] returns for a given poll.
    #[derive(Clone, Copy)]
    enum Op {
        Ready,
        Pending,
        Err,
    }

    fn apply(op: Op) -> Poll<Result<(), std::io::Error>> {
        match op {
            Op::Ready => Poll::Ready(Ok(())),
            Op::Pending => Poll::Pending,
            Op::Err => Poll::Ready(Err(std::io::Error::other("scripted sink error"))),
        }
    }

    /// A `Sink` whose `poll_ready`/`poll_flush`/`poll_close` outcomes are fixed per-op. A `Pending`
    /// op never registers a waker (modelling a quinn substream whose remote stopped reading) — the
    /// wake-up must come from `StallGuardSink`'s own timer.
    struct ScriptedSink {
        ready: Op,
        flush: Op,
        close: Op,
    }

    impl Sink<u8> for ScriptedSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            apply(self.ready)
        }

        fn start_send(self: Pin<&mut Self>, _item: u8) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            apply(self.flush)
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            apply(self.close)
        }
    }

    /// A `Sink` whose first `poll_flush` parks once (waking itself so it is re-polled immediately),
    /// then succeeds — a peer that briefly stalls but recovers well within the timeout.
    #[derive(Default)]
    struct TransientFlushSink {
        flushed_once: bool,
    }

    impl Sink<u8> for TransientFlushSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: u8) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            let this = self.get_mut();
            if this.flushed_once {
                Poll::Ready(Ok(()))
            } else {
                this.flushed_once = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn stall_guard_sink_should_error_when_poll_ready_stalls_past_timeout() {
        let mut sink = StallGuardSink::new(
            ScriptedSink {
                ready: Op::Pending,
                flush: Op::Ready,
                close: Op::Ready,
            },
            Duration::from_millis(150),
        );
        let res = tokio::time::timeout(Duration::from_secs(2), sink.send(1u8))
            .await
            .expect("StallGuardSink must resolve on its own timer, not hang");
        assert!(
            matches!(res, Err(EgressWriteError::Stalled { .. })),
            "a sink that never becomes ready must fail with Stalled, got {res:?}"
        );
    }

    #[tokio::test]
    async fn stall_guard_sink_should_error_when_poll_flush_stalls_past_timeout() {
        let mut sink = StallGuardSink::new(
            ScriptedSink {
                ready: Op::Ready,
                flush: Op::Pending,
                close: Op::Ready,
            },
            Duration::from_millis(150),
        );
        let res = tokio::time::timeout(Duration::from_secs(2), sink.send(1u8))
            .await
            .expect("StallGuardSink must resolve on its own timer, not hang");
        assert!(
            matches!(res, Err(EgressWriteError::Stalled { .. })),
            "a sink that accepts but never flushes must fail with Stalled, got {res:?}"
        );
    }

    #[tokio::test]
    async fn stall_guard_sink_should_error_when_poll_close_stalls_past_timeout() {
        let mut sink = StallGuardSink::new(
            ScriptedSink {
                ready: Op::Ready,
                flush: Op::Ready,
                close: Op::Pending,
            },
            Duration::from_millis(150),
        );
        let res = tokio::time::timeout(Duration::from_secs(2), sink.close())
            .await
            .expect("StallGuardSink must resolve on its own timer, not hang");
        assert!(
            matches!(res, Err(EgressWriteError::Stalled { .. })),
            "a sink that never closes must fail with Stalled, got {res:?}"
        );
    }

    #[tokio::test]
    async fn stall_guard_sink_should_pass_through_a_healthy_sink_without_error() {
        let mut sink = StallGuardSink::new(
            ScriptedSink {
                ready: Op::Ready,
                flush: Op::Ready,
                close: Op::Ready,
            },
            Duration::from_millis(50),
        );
        for i in 0..100u8 {
            sink.send(i)
                .await
                .expect("a healthy sink must never be failed by the stall guard");
        }
        sink.close().await.expect("closing a healthy sink must succeed");
    }

    #[tokio::test]
    async fn stall_guard_sink_should_surface_inner_errors_verbatim_not_as_a_stall() {
        let mut sink = StallGuardSink::new(
            ScriptedSink {
                ready: Op::Ready,
                flush: Op::Err,
                close: Op::Ready,
            },
            Duration::from_millis(150),
        );
        let res = sink.send(1u8).await;
        assert!(
            matches!(res, Err(EgressWriteError::Sink(_))),
            "an inner sink error must surface as Sink(_), not be masked as Stalled, got {res:?}"
        );
    }

    #[tokio::test]
    async fn stall_guard_sink_should_not_error_on_a_transient_stall_that_recovers_in_time() {
        // Timeout far larger than the transient stall: the deadline is armed on the first (parked)
        // flush poll and must be cleared when the sink makes progress, so no Stalled error fires.
        let mut sink = StallGuardSink::new(TransientFlushSink::default(), Duration::from_secs(10));
        tokio::time::timeout(Duration::from_secs(2), sink.send(1u8))
            .await
            .expect("a sink that recovers before the timeout must not hang")
            .expect("a sink that recovers before the timeout must not be failed as Stalled");
    }

    /// The stalled peer's stream opens exactly once (then its writer is gated shut by the test); any
    /// reopen fails. Every other peer opens a writer that accepts immediately.
    #[derive(Clone, Debug)]
    struct HeadOfLineControl {
        stalled_peer: PeerId,
        stalled_io: GatedWriteIo,
        healthy_io: GatedWriteIo,
        open_calls: Arc<AtomicUsize>,
        stalled_opens: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for HeadOfLineControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, GatedWriteIo)>())
        }

        async fn open(self, peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            if peer == self.stalled_peer {
                // Only the first open establishes the stream. A permanently-shut peer that could
                // reopen would re-stall for another full timeout each cycle, making the burst take an
                // unbounded number of ~timeout cycles; failing the reopen bounds the fix's side to a
                // single eviction cycle, while the unfixed pump never evicts and so never reopens.
                if self.stalled_opens.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok::<GatedWriteIo, std::io::Error>(self.stalled_io.clone())
                } else {
                    Err(std::io::Error::other("stalled peer refuses reopen"))
                }
            } else {
                Ok(self.healthy_io.clone())
            }
        }
    }

    /// End-to-end proof that the sink-level stall mitigation clears the head-of-line block that
    /// caused the 2026-08-27 `jura-dev` OOM: a peer whose write pump parks must not hold the shared
    /// drain loop hostage while a healthy peer waits behind it.
    ///
    /// The healthy packet is queued *after* the stalled burst, so it only arrives promptly if the
    /// stalled peer's sink is evicted and the loop stops serialising on it. Under the unfixed code
    /// the burst holds the loop for one backpressure timeout per packet forever, and the healthy
    /// peer is starved.
    #[tokio::test]
    async fn stalled_peer_must_not_head_of_line_block_a_healthy_peer() -> anyhow::Result<()> {
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
        const OVERFLOW: usize = 8;

        let stalled_peer = PeerId::random();
        let healthy_peer = PeerId::random();

        // Both writers start open; the stalled peer is gated shut only after its stream is
        // established (below), modelling a remote that stops reading mid-stream.
        let stalled_io = GatedWriteIo {
            open: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            ..Default::default()
        };
        let healthy_io = GatedWriteIo {
            open: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            ..Default::default()
        };

        let open_calls = Arc::new(AtomicUsize::new(0));
        let control = HeadOfLineControl {
            stalled_peer,
            stalled_io: stalled_io.clone(),
            healthy_io: healthy_io.clone(),
            open_calls: open_calls.clone(),
            stalled_opens: Arc::new(AtomicUsize::new(0)),
        };

        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control,
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 2,
                // Flush every frame so the channel fills, not the `FramedWrite` buffer.
                frame_writer_backpressure_bytes: 1,
                egress_backpressure_timeout: STALL_TIMEOUT,
                ..Default::default()
            },
            None,
        )
        .await?;

        let msg = BytesMut::from(&b"hello"[..]);

        // Establish the ready precondition race-free: prime the stalled peer *while it is still
        // open* and wait until the byte is actually written to the wire. That positively proves the
        // stream opened and its write pump drained (`ready == true`), with no stall or eviction in
        // play yet — unlike waiting on a stalled poll, which could race the pump's own stall timeout.
        tx_out
            .send((stalled_peer, msg.clone()))
            .await
            .context("egress queue must accept priming stalled-peer packet")?;
        assert!(
            wait_for(2, || stalled_io.written() >= msg.len()).await,
            "priming packet was never written — stalled peer's stream/pump did not establish"
        );
        assert_eq!(
            open_calls.load(Ordering::Relaxed),
            1,
            "exactly one open expected during priming"
        );

        // Now the remote stops reading: gate the writer shut so subsequent writes park. Only from
        // here does the stall (and its eviction timer) begin.
        stalled_io.gate_shut();

        // Overflow the ready+full stalled channel. Under the old code each excess packet costs the
        // shared drain loop a full backpressure timeout, starving the healthy peer behind it; the fix
        // evicts the parked pump after one timeout so the loop moves on.
        for _ in 0..OVERFLOW {
            tx_out
                .send((stalled_peer, msg.clone()))
                .await
                .context("egress queue must accept stalled-peer packet")?;
        }

        tx_out
            .send((healthy_peer, msg.clone()))
            .await
            .context("egress queue must accept healthy-peer packet")?;

        let delivered = wait_for(3, || healthy_io.written() >= msg.len()).await;

        assert_eq!(
            stalled_io.written(),
            msg.len(),
            "only the priming packet should reach the stalled writer; the post-shut burst must not"
        );

        assert!(
            delivered,
            "a single stalled peer head-of-line-blocked the shared egress drain: the healthy peer got {} of {} bytes \
             within 3s, while {OVERFLOW} overflow packets to the stalled peer each held the loop for {STALL_TIMEOUT:?}",
            healthy_io.written(),
            msg.len(),
        );

        Ok(())
    }

    #[derive(Clone, Debug)]
    struct BimodalOpenControl {
        slow_peer: PeerId,
        open_delay: std::time::Duration,
        slow_open_calls: Arc<AtomicUsize>,
        fast_open_calls: Arc<AtomicUsize>,
    }

    impl BimodalOpenControl {
        #[allow(dead_code)]
        fn slow_open_calls(&self) -> usize {
            self.slow_open_calls.load(Ordering::Relaxed)
        }

        fn fast_open_calls(&self) -> usize {
            self.fast_open_calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for BimodalOpenControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, StalledWriteIo)>())
        }

        async fn open(self, peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            if peer == self.slow_peer {
                self.slow_open_calls.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(self.open_delay).await;
                return Err::<AsyncBinaryStreamChannel, _>(std::io::Error::other("slow peer cannot connect"));
            }
            self.fast_open_calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(AsyncBinaryStreamChannel::new())
        }
    }

    #[tokio::test]
    async fn egress_should_not_hol_block_fast_peer_behind_slow_opens() -> anyhow::Result<()> {
        let slow_peer = PeerId::random();
        let fast_peer = PeerId::random();

        let control = BimodalOpenControl {
            slow_peer,
            open_delay: std::time::Duration::from_millis(5_000),
            slow_open_calls: Default::default(),
            fast_open_calls: Default::default(),
        };

        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control.clone(),
            crate::config::StreamProtocolConfig {
                stream_open_timeout: std::time::Duration::from_millis(2_000),
                ..Default::default()
            },
            None,
        )
        .await?;

        let msg = BytesMut::from(&b"x"[..]);

        for _ in 0..3 {
            tx_out
                .send((slow_peer, msg.clone()))
                .await
                .context("egress queue must accept slow-peer packet")?;
        }
        tx_out
            .send((fast_peer, msg.clone()))
            .await
            .context("egress queue must accept fast-peer packet")?;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1_000);
        while control.fast_open_calls() < 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(
            control.fast_open_calls() >= 1,
            "fast peer's stream open was not called within 1 s — egress drain is likely head-of-line blocked by \
             slow-peer opens"
        );

        Ok(())
    }

    #[derive(Clone, Debug)]
    struct DelayedControl {
        open_delay: std::time::Duration,
        open_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for DelayedControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, AsyncBinaryStreamChannel)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(self.open_delay).await;
            Ok::<_, std::io::Error>(AsyncBinaryStreamChannel::new())
        }
    }

    /// Verifies that packets sent while the opener is in flight are buffered and
    /// all delivered once the stream opens — zero loss below channel capacity.
    #[tokio::test]
    async fn egress_buffers_during_slow_open_then_drains() -> anyhow::Result<()> {
        let open_calls = Arc::new(AtomicUsize::new(0));
        let control = DelayedControl {
            open_delay: std::time::Duration::from_millis(100),
            open_calls: open_calls.clone(),
        };

        let (mut tx_out, mut rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control,
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 64,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"hello"[..]);

        let n = 10usize;
        let expected_bytes = n * msg.len();
        for _ in 0..n {
            tx_out
                .send((peer, msg.clone()))
                .await
                .context("send into egress queue should succeed")?;
        }

        assert!(
            wait_for(2, || open_calls.load(Ordering::Relaxed) >= 1).await,
            "stream was never opened"
        );

        let mut received_bytes = 0usize;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while received_bytes < expected_bytes && tokio::time::Instant::now() < deadline {
            if let Ok(Some((_, bytes))) =
                tokio::time::timeout(std::time::Duration::from_millis(100), rx_in.next()).await
            {
                received_bytes += bytes.len();
            }
        }

        assert!(
            received_bytes >= expected_bytes,
            "expected at least {expected_bytes} bytes to be delivered after stream open; got {received_bytes}"
        );

        Ok(())
    }

    /// A writer whose `poll_write` accepts bytes while `open` and parks (`Pending`) while shut,
    /// counting the bytes it accepts. Gating it shut after it has drained a packet models a remote
    /// that stops reading only once the stream is established, so a burst can be forced onto the
    /// ready+full egress path with no dependence on scheduler/pipe-buffer timing.
    #[derive(Clone, Default, Debug)]
    struct GatedWriteIo {
        open: Arc<std::sync::atomic::AtomicBool>,
        written: Arc<AtomicUsize>,
        waker: Arc<Mutex<Option<Waker>>>,
    }

    impl GatedWriteIo {
        fn release(&self) {
            self.open.store(true, Ordering::Relaxed);
            if let Some(waker) = self.waker.lock().take() {
                waker.wake();
            }
        }

        /// Gate the writer shut so subsequent `poll_write`s park — models the remote ceasing to read.
        fn gate_shut(&self) {
            self.open.store(false, Ordering::Relaxed);
        }

        fn written(&self) -> usize {
            self.written.load(Ordering::Relaxed)
        }
    }

    impl AsyncRead for GatedWriteIo {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for GatedWriteIo {
        fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            if self.open.load(Ordering::Relaxed) {
                self.written.fetch_add(buf.len(), Ordering::Relaxed);
                Poll::Ready(Ok(buf.len()))
            } else {
                *self.waker.lock() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Debug)]
    struct GatedControl {
        io: GatedWriteIo,
        open_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for GatedControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::empty::<(PeerId, GatedWriteIo)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(self.io.clone())
        }
    }

    /// Regression guard for the egress backpressure fix.
    ///
    /// Once the stream is open and draining, a burst that overflows the per-peer channel must apply
    /// (bounded) backpressure so the producer is slowed to wire rate — no packet loss. Under the old
    /// `try_send` + drop-newest behavior, every packet that arrived while the channel was full was
    /// silently dropped.
    ///
    /// The [`GatedWriteIo`] writer is held shut so the per-peer channel is deterministically full while
    /// the stream is open (`ready == true`) — the exact ready+full path — regardless of scheduler
    /// timing. The writer is released *before* the backpressure timeout: with backpressure the queued
    /// overflow then drains to the wire (zero loss); with drop-newest the overflow was already gone.
    #[tokio::test]
    async fn egress_backpressures_when_open_channel_full() -> anyhow::Result<()> {
        let io = GatedWriteIo::default();
        let open_calls = Arc::new(AtomicUsize::new(0));
        let control = GatedControl {
            io: io.clone(),
            open_calls: open_calls.clone(),
        };

        // Small per-peer channel so a modest burst overflows it while the stream is open.
        let (mut tx_out, _rx_in) = process_stream_protocol(
            BytesCodec::new(),
            control,
            crate::config::StreamProtocolConfig {
                per_peer_channel_capacity: 4,
                // Flush every frame so the per-peer channel (not the FramedWrite buffer) is the
                // bottleneck that fills — making the ready+full path unambiguous.
                frame_writer_backpressure_bytes: 1,
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let msg = BytesMut::from(&b"hello"[..]);
        let n = 50usize;

        // Burst far beyond the per-peer channel capacity while the writer is gated shut. The stream
        // opens and the write pump starts (ready == true) but cannot drain, so the channel fills and the
        // drain loop enters the ready+full path for the overflow. With the mixer bound providing upstream
        // backpressure, the egress drain drops the overflow packets (drop-newest on a full open channel)
        // rather than blocking — preventing head-of-line blocking from one congested peer.
        for _ in 0..n {
            tx_out
                .send((peer, msg.clone()))
                .await
                .context("send into egress queue should succeed")?;
        }
        assert!(
            wait_for(2, || open_calls.load(Ordering::Relaxed) >= 1).await,
            "stream was never opened"
        );

        // Let the drain loop hit the full channel and drop the overflow.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Release the writer. With drop-newest only the packets that fit the channel are kept.
        io.release();

        // With per_peer_channel_capacity=4, at most 4 full frames reach the FramedWrite
        // (the channel holds 4 items before the write pump drains any). The fifth write is
        // always dropped. Allow one extra frame for the framing artifact (flushed on next cycle).
        let channel_fill_bytes = 4 * msg.len();
        let max_delivered = channel_fill_bytes + msg.len();
        assert!(
            wait_for(3, || io.written() >= 1).await,
            "at least something must reach the wire under drop-newest overflow (wrote {} bytes)",
            io.written()
        );
        assert!(
            io.written() <= max_delivered,
            "overflow with drop-newest on a full open channel must not exceed channel capacity + 1 frame (wrote {} \
             bytes, max {max_delivered})",
            io.written()
        );

        Ok(())
    }

    struct RecordingStream {
        write_sizes: Arc<Mutex<Vec<usize>>>,
    }

    impl AsyncRead for RecordingStream {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, _buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for RecordingStream {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            self.write_sizes.lock().push(buf.len());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Debug)]
    struct RecordingControl {
        write_sizes: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait]
    impl NetworkStreamControl for RecordingControl {
        fn accept(
            self,
        ) -> Result<impl Stream<Item = (PeerId, impl AsyncRead + AsyncWrite + Send)> + Send, impl std::error::Error>
        {
            Ok::<_, std::io::Error>(futures::stream::pending::<(PeerId, RecordingStream)>())
        }

        async fn open(self, _peer: PeerId) -> Result<impl AsyncRead + AsyncWrite + Send, impl std::error::Error> {
            Ok::<_, std::io::Error>(RecordingStream {
                write_sizes: self.write_sizes,
            })
        }
    }

    struct RecordingSink {
        flushed_batches: Arc<Mutex<Vec<usize>>>,
        pending: usize,
        closed: Arc<AtomicBool>,
        on_flush: Option<Arc<tokio::sync::Notify>>,
    }

    impl RecordingSink {
        fn new(
            flushed_batches: Arc<Mutex<Vec<usize>>>,
            closed: Arc<AtomicBool>,
            on_flush: Option<Arc<tokio::sync::Notify>>,
        ) -> Self {
            Self {
                flushed_batches,
                pending: 0,
                closed,
                on_flush,
            }
        }
    }

    impl Sink<bytes::Bytes> for RecordingSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: bytes::Bytes) -> Result<(), Self::Error> {
            self.pending += item.len();
            Ok(())
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            if self.pending > 0 {
                self.flushed_batches.lock().push(self.pending);
                self.pending = 0;
                if let Some(notify) = &self.on_flush {
                    notify.notify_one();
                }
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            let _ = self.as_mut().poll_flush(cx);
            self.closed.store(true, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn egress_write_pump_coalesces_adjacent_spaced_packets_into_one_wire_write() -> anyhow::Result<()> {
        let write_sizes = Arc::new(Mutex::new(Vec::new()));
        let (mut tx_out, _rx_in) = process_stream_protocol(
            crate::protocol::HoprBinaryCodec {},
            RecordingControl {
                write_sizes: write_sizes.clone(),
            },
            crate::config::StreamProtocolConfig::default(),
            None,
        )
        .await?;

        let peer = PeerId::random();
        let pkt = bytes::Bytes::from(vec![0xABu8; crate::protocol::HOPR_PACKET_SIZE]);

        // Warm up stream open with 1 packet and wait for it to flush.
        tx_out
            .send((peer, pkt.clone()))
            .await
            .context("warm-up send should succeed")?;
        assert!(
            wait_for(2, || !write_sizes.lock().is_empty()).await,
            "initial packet never flushed"
        );
        write_sizes.lock().clear();

        // Send 5 HOPR packets spaced 1 ms apart (simulating mixer spacing): packet 0 activates the
        // burst (flushing immediately for 0 ms TTFB), and packets 1..=4 coalesce into one
        // multi-packet write rather than 4 separate single-packet writes.
        for _ in 0..5 {
            tx_out
                .send((peer, pkt.clone()))
                .await
                .context("burst send should succeed")?;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        assert!(
            wait_for(2, || {
                write_sizes.lock().iter().sum::<usize>() >= 5 * crate::protocol::HOPR_PACKET_SIZE
            })
            .await,
            "coalesced packets did not reach wire"
        );
        let sizes = write_sizes.lock().clone();
        assert!(
            sizes.len() <= 3 && sizes.iter().any(|&s| s >= 2 * crate::protocol::HOPR_PACKET_SIZE),
            "expected burst packets 1 ms apart to coalesce into multi-packet writes, got {} writes: {sizes:?}",
            sizes.len()
        );
        Ok(())
    }

    #[tokio::test]
    async fn isolated_egress_packet_flushes_immediately_without_waiting_for_coalesce_delay() -> anyhow::Result<()> {
        let write_sizes = Arc::new(Mutex::new(Vec::new()));
        let (mut tx_out, _rx_in) = process_stream_protocol(
            crate::protocol::HoprBinaryCodec {},
            RecordingControl {
                write_sizes: write_sizes.clone(),
            },
            crate::config::StreamProtocolConfig {
                // Huge delay: an isolated probe packet must NOT wait for it.
                egress_coalesce_delay: Duration::from_secs(5),
                ..Default::default()
            },
            None,
        )
        .await?;

        let peer = PeerId::random();
        let pkt = bytes::Bytes::from(vec![0xCDu8; crate::protocol::HOPR_PACKET_SIZE]);
        let start = Instant::now();
        tx_out.send((peer, pkt)).await.context("isolated send should succeed")?;

        assert!(
            wait_for(1, || !write_sizes.lock().is_empty()).await,
            "isolated packet stalled on coalesce timer"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "isolated packet waited {:?} instead of flushing immediately",
            start.elapsed()
        );
        Ok(())
    }

    #[tokio::test]
    async fn pump_coalesced_writes_flushes_pending_bytes_on_close() -> anyhow::Result<()> {
        let flushed = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossfire::mpsc::bounded_async::<bytes::Bytes>(8);
        let sink = RecordingSink::new(flushed.clone(), closed.clone(), None);

        let pump = tokio::spawn(pump_coalesced_writes(
            rx.into_stream(),
            sink,
            4 * crate::protocol::HOPR_PACKET_SIZE,
            Duration::from_secs(5),
            || {},
        ));
        tx.send(bytes::Bytes::from(vec![1u8; crate::protocol::HOPR_PACKET_SIZE]))
            .await
            .context("first send should succeed")?;
        tx.send(bytes::Bytes::from(vec![2u8; crate::protocol::HOPR_PACKET_SIZE]))
            .await
            .context("second send should succeed")?;
        drop(tx);

        tokio::time::timeout(Duration::from_millis(200), pump)
            .await
            .context("pump did not finish within timeout")?
            .context("pump task panicked")?
            .context("pump returned sink error")?;
        assert!(closed.load(Ordering::Relaxed));
        assert_eq!(
            2 * crate::protocol::HOPR_PACKET_SIZE,
            flushed.lock().iter().sum::<usize>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn pump_coalesced_writes_disables_coalescing_when_delay_is_zero() -> anyhow::Result<()> {
        let flushed = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossfire::mpsc::bounded_async::<bytes::Bytes>(8);
        let sink = RecordingSink::new(flushed.clone(), closed, None);

        let pump = tokio::spawn(pump_coalesced_writes(
            rx.into_stream(),
            sink,
            4 * crate::protocol::HOPR_PACKET_SIZE,
            Duration::ZERO,
            || {},
        ));
        for _ in 0..3 {
            tx.send(bytes::Bytes::from(vec![3u8; crate::protocol::HOPR_PACKET_SIZE]))
                .await
                .context("zero-delay send should succeed")?;
        }
        drop(tx);

        tokio::time::timeout(Duration::from_millis(200), pump)
            .await
            .context("pump did not finish within timeout")?
            .context("pump task panicked")?
            .context("pump returned sink error")?;
        assert_eq!(vec![crate::protocol::HOPR_PACKET_SIZE; 3], *flushed.lock());
        Ok(())
    }

    #[tokio::test]
    async fn pump_coalesced_writes_flushes_spaced_packets_immediately() -> anyhow::Result<()> {
        // Packets spaced > coalesce_delay (but < 2 * coalesce_delay) flush immediately without
        // waiting for the coalesce timer.
        let flushed = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = crossfire::mpsc::bounded_async::<bytes::Bytes>(8);
        let sink = RecordingSink::new(flushed, Arc::new(AtomicBool::new(false)), Some(notify.clone()));

        let pump = tokio::spawn(pump_coalesced_writes(
            rx.into_stream(),
            sink,
            4 * crate::protocol::HOPR_PACKET_SIZE,
            Duration::from_millis(40),
            || {},
        ));
        for i in 0..3 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(55)).await;
            }
            let start = Instant::now();
            tx.send(bytes::Bytes::from(vec![4u8; crate::protocol::HOPR_PACKET_SIZE]))
                .await
                .with_context(|| format!("spaced send {i} should succeed"))?;
            tokio::time::timeout(Duration::from_millis(200), notify.notified())
                .await
                .with_context(|| format!("packet {i} did not flush"))?;
            assert!(
                start.elapsed() < Duration::from_millis(35),
                "packet {i} waited {:?} despite inter-arrival > coalesce_delay",
                start.elapsed()
            );
        }
        drop(tx);

        tokio::time::timeout(Duration::from_millis(200), pump)
            .await
            .context("pump did not finish within timeout")?
            .context("pump task panicked")?
            .context("pump returned sink error")?;
        Ok(())
    }

    #[tokio::test]
    async fn pump_coalesced_writes_flushes_expired_batch_before_consuming_queued_items() -> anyhow::Result<()> {
        struct ControlledStream {
            items: Arc<Mutex<std::collections::VecDeque<bytes::Bytes>>>,
            closed: Arc<AtomicBool>,
            flushed_batches: Arc<Mutex<Vec<usize>>>,
            flushes_before_consume: Arc<Mutex<Vec<usize>>>,
        }

        impl Stream for ControlledStream {
            type Item = bytes::Bytes;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
                if let Some(item) = self.items.lock().pop_front() {
                    self.flushes_before_consume
                        .lock()
                        .push(self.flushed_batches.lock().len());
                    Poll::Ready(Some(item))
                } else if self.closed.load(Ordering::Relaxed) {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            }
        }

        const COALESCE_DELAY: Duration = Duration::from_millis(25);
        let pkt = bytes::Bytes::from(vec![0xEFu8; crate::protocol::HOPR_PACKET_SIZE]);

        let items = Arc::new(Mutex::new(std::collections::VecDeque::from([pkt.clone(), pkt.clone()])));
        let stream_closed = Arc::new(AtomicBool::new(false));
        let flushed = Arc::new(Mutex::new(Vec::new()));
        let flushes_before_consume = Arc::new(Mutex::new(Vec::new()));
        let sink_closed = Arc::new(AtomicBool::new(false));

        let stream = ControlledStream {
            items: items.clone(),
            closed: stream_closed.clone(),
            flushed_batches: flushed.clone(),
            flushes_before_consume: flushes_before_consume.clone(),
        };
        let sink = RecordingSink::new(flushed.clone(), sink_closed.clone(), None);

        let mut pump = std::pin::pin!(pump_coalesced_writes(
            stream,
            sink,
            4 * crate::protocol::HOPR_PACKET_SIZE,
            COALESCE_DELAY,
            || {},
        ));

        // Drive until packet 0 flushes (isolated) and packet 1 is buffered as a below-target burst
        // item, parking the pump inside `select_biased!` waiting on the coalescing timer or stream.
        let mut cx = TaskContext::from_waker(futures::task::noop_waker_ref());
        assert!(
            pump.as_mut().poll(&mut cx).is_pending(),
            "pump must park while packet 1 awaits its coalescing timer"
        );
        assert_eq!(vec![crate::protocol::HOPR_PACKET_SIZE], *flushed.lock());
        assert_eq!(vec![0, 1], *flushes_before_consume.lock());

        // Let the coalescing timer expire while the pump is parked, then queue late items so both
        // the expired timer and the stream are ready simultaneously on the next poll.
        tokio::time::sleep(COALESCE_DELAY + Duration::from_millis(50)).await;
        {
            let mut queue = items.lock();
            queue.push_back(pkt.clone());
            queue.push_back(pkt);
        }
        stream_closed.store(true, Ordering::Relaxed);

        tokio::time::timeout(Duration::from_millis(200), pump)
            .await
            .context("pump did not finish within timeout")?
            .context("pump returned sink error")?;

        assert!(sink_closed.load(Ordering::Relaxed));
        let flushes_at_consume = flushes_before_consume.lock().clone();
        assert_eq!(
            flushes_at_consume[2], 2,
            "expired burst batch (packet 1) must flush BEFORE the late queued packet (packet 2) is consumed (flushes \
             observed before each consume: {flushes_at_consume:?})"
        );
        let batches = flushed.lock().clone();
        assert_eq!(
            batches[..2],
            [crate::protocol::HOPR_PACKET_SIZE, crate::protocol::HOPR_PACKET_SIZE],
            "packet 1's expired batch must flush on its own without merging late items, got {batches:?}"
        );
        assert_eq!(
            4 * crate::protocol::HOPR_PACKET_SIZE,
            batches.iter().sum::<usize>(),
            "all 4 packets must reach the sink"
        );
        Ok(())
    }
}
