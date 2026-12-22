//! Stage 3A production tile Data Plane engine wired behind [`PacketPipelineBuilder`].
//!
//! Connects the caller's existing async `Stream`/`Sink` interfaces to single-owner synchronous
//! [`hopr_tile::Tile`] workers (`DecodeTile`, `EncodeTile`, `AckOutTile`, and role-specific
//! `TicketTile` / `ExitShareTile`) through bounded SPSC rings and fixed 4 KiB slabs.

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{SinkExt, StreamExt, task::AtomicWaker};
use hopr_api::{
    PeerId,
    node::TicketEvent,
    types::{
        crypto::prelude::*,
        internal::{prelude::*, routing::ResolvedTransportRouting},
    },
};
use hopr_crypto_packet::{HoprPixSpec, HoprShareResolution, HoprSurb};
use hopr_protocol_app::prelude::*;
use hopr_protocol_hopr::prelude::*;
use hopr_protocol_pix::ExitAcknowledgementShareProcessor;
use hopr_tile::{
    CooperativeConfig, CooperativeRunner, FragDesc, FragKind, FreeTx, LinkPolicy, LinkRx, LinkTx, Placement, PushError,
    SLOT_SIZE, SlabAccess, SlabOwner, SlabOwnerId, StopHandle, ThreadedConfig, ThreadedRunner, TickOutcome, Tile,
    TileError, TileMetrics, TileWaker, TopologyBuilder,
};
use hopr_transport_mixer::{MixerConfig, MixerType, pool};
use hopr_utils::{
    network_types::timeout::TimeoutSinkExt,
    runtime::{Abortable, AbortableList},
};
use tracing::{Instrument, instrument::WithSubscriber};

use super::{SharedTileWaker, registry::PeerRegistry};
use crate::{
    PeerProtocolCounterRegistry,
    protocol::{
        pipeline::{
            NodeType, PacketPipelineConfig, PacketPipelineProcesses, QUEUE_SEND_TIMEOUT, TileMemoryProfile,
            TilePipelineConfig,
            ack_batcher::{AckBatch, PeerAckBatcher},
        },
        stream::{PeerSink, TilePeerEgress},
    },
    trace_context::{ContextSink, WithContext},
};

/// Fused Stage 3B egress configuration injected by `HoprTransport::run_inner` when Poisson mixing
/// and per-peer stream egress run directly on tile threads instead of `MixerForwarder` + `stream.rs`.
pub(crate) struct FusedTileEgress {
    pub(crate) mixer_cfg: MixerConfig,
    pub(crate) peer_egress: TilePeerEgress<Bytes>,
}

const MAX_BATCH: usize = 32;
const BACKPRESSURE_YIELD_INTERVAL: Duration = Duration::from_micros(200);
const STALL_POLL_DELAY_NS: u64 = 100_000;
const APP_OUT_CHANNEL_CAPACITY: usize = 4_096;
const TICKET_EVENTS_CHANNEL_CAPACITY: usize = 4_096;
const SSA_EVENTS_CHANNEL_CAPACITY: usize = 1_024;
const ENCODE_INPUT_CHANNEL_CAPACITY: usize = 1_024;

/// Flag stored in [`FragDesc::len`] for `FragKind::HalfKey` descriptors carrying a real half-key.
const REAL_HALF_KEY_FLAG: u16 = 1;
/// Flag stored in [`FragDesc::len`] for `FragKind::HalfKey` descriptors requesting a random ack.
const RANDOM_ACK_FLAG: u16 = 0;

type AppOutMsg = WithContext<(HoprPseudonym, ApplicationDataIn)>;
type AppOutTx = crossfire::MAsyncTx<crossfire::mpsc::Array<AppOutMsg>>;
type TicketEventTx = crossfire::MAsyncTx<crossfire::mpsc::Array<TicketEvent>>;
type SsaEventTx = crossfire::MAsyncTx<crossfire::mpsc::Array<HoprShareResolution>>;
type AckInTx = crossfire::Tx<crossfire::spsc::Array<ProdAckBatchMsg>>;
type AckInRx = crossfire::Rx<crossfire::spsc::Array<ProdAckBatchMsg>>;
type EncodeReqTx = crossfire::Tx<crossfire::spsc::Array<ProdEncodeRequest>>;
type EncodeReqRx = crossfire::Rx<crossfire::spsc::Array<ProdEncodeRequest>>;

/// Dekker-safe async wakeup signal notified by synchronous tile threads without allocating or
/// requiring a specific async runtime.
#[derive(Default)]
struct AsyncSignal {
    signaled: AtomicBool,
    waker: AtomicWaker,
}

impl AsyncSignal {
    #[inline]
    fn notify(&self) {
        self.signaled.store(true, Ordering::Release);
        self.waker.wake();
    }

    fn wait(&self) -> AsyncSignalFuture<'_> {
        AsyncSignalFuture { signal: self }
    }
}

struct AsyncSignalFuture<'a> {
    signal: &'a AsyncSignal,
}

impl Future for AsyncSignalFuture<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.signal.signaled.swap(false, Ordering::AcqRel) {
            return Poll::Ready(());
        }
        self.signal.waker.register(cx.waker());
        if self.signal.signaled.swap(false, Ordering::AcqRel) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

struct ProdEncodeRequest {
    routing: ResolvedTransportRouting<HoprSurb>,
    data: ApplicationDataOut,
    span: tracing::Span,
}

struct ProdAckBatchMsg {
    peer: OffchainPublicKey,
    acks: Vec<Acknowledgement>,
    span: tracing::Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TopologyPlan {
    decode_tiles: usize,
    encode_tiles: usize,
    single_cooperative_group: bool,
    net_slab_slots: usize,
    encode_slab_slots: usize,
    ack_slab_slots: usize,
    ring_depth: usize,
    pin_cores: bool,
}

fn resolve_topology_plan(
    node_type: NodeType,
    tile_cfg: TilePipelineConfig,
    available_parallelism: usize,
) -> TopologyPlan {
    let cpus = available_parallelism.max(1);
    let has_explicit_counts = tile_cfg.decode_tiles.is_some() || tile_cfg.encode_tiles.is_some();

    let (default_d, default_m, single_group) = if tile_cfg.memory_profile == TileMemoryProfile::Edge {
        (1, 1, !has_explicit_counts)
    } else {
        match node_type {
            NodeType::Relay => {
                if cpus >= 8 {
                    (4, 2, false)
                } else if cpus >= 4 {
                    (3, 1, false)
                } else {
                    (1, 1, false)
                }
            }
            NodeType::Exit | NodeType::Entry => {
                if cpus >= 8 {
                    (2, 4, false)
                } else if cpus >= 4 {
                    (1, 2, false)
                } else {
                    (1, 1, false)
                }
            }
        }
    };

    let decode_tiles = tile_cfg.decode_tiles.filter(|&n| n > 0).unwrap_or(default_d);
    let encode_tiles = tile_cfg.encode_tiles.filter(|&n| n > 0).unwrap_or(default_m);

    let (net_slab_slots, encode_slab_slots, ack_slab_slots, ring_depth) = match tile_cfg.memory_profile {
        TileMemoryProfile::Edge => (256, 128, 128, 128),
        TileMemoryProfile::Relay => (1_024, 512, 256, 512),
        TileMemoryProfile::HighThroughput => (4_096, 2_048, 1_024, 2_048),
    };

    TopologyPlan {
        decode_tiles,
        encode_tiles,
        single_cooperative_group: single_group && !tile_cfg.pin_cores,
        net_slab_slots,
        encode_slab_slots,
        ack_slab_slots,
        ring_depth,
        pin_cores: tile_cfg.pin_cores,
    }
}

#[inline]
fn routing_pseudonym(routing: &ResolvedTransportRouting<HoprSurb>) -> HoprPseudonym {
    match routing {
        ResolvedTransportRouting::Forward { pseudonym, .. } => *pseudonym,
        ResolvedTransportRouting::Return(sender_id, _) => sender_id.pseudonym(),
    }
}

#[inline]
fn pseudonym_shard(pseudonym: &HoprPseudonym, encode_tiles: usize) -> usize {
    if encode_tiles <= 1 {
        return 0;
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let bytes: &[u8] = pseudonym.as_ref();
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize) % encode_tiles
}

enum TileRunnerHandle {
    Cooperative(CooperativeRunner),
    Threaded(ThreadedRunner),
}

impl TileRunnerHandle {
    fn stop_handle(&self) -> StopHandle {
        match self {
            Self::Cooperative(r) => r.stop_handle(),
            Self::Threaded(r) => r.stop_handle(),
        }
    }

    fn stop_and_join(self) -> Result<(), TileError> {
        match self {
            Self::Cooperative(r) => r.stop_and_join(),
            Self::Threaded(r) => r.stop_and_join(),
        }
    }
}

struct TileSupervisorGuard {
    stop_flag: Arc<AtomicBool>,
    stop_handle: StopHandle,
    egress_signal: Option<Arc<AsyncSignal>>,
    runner: parking_lot::Mutex<Option<TileRunnerHandle>>,
    stopped: AtomicBool,
}

impl TileSupervisorGuard {
    fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.stop_handle.stop();
        if let Some(ref signal) = self.egress_signal {
            signal.notify();
        }
        if let Some(runner) = self.runner.lock().take()
            && let Err(error) = runner.stop_and_join()
        {
            tracing::error!(%error, "tile pipeline worker exited with error during shutdown");
        }
        self.stopped.store(true, Ordering::Release);
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

impl Drop for TileSupervisorGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TileSupervisedTask<A> {
    inner: A,
    guard: Arc<TileSupervisorGuard>,
}

impl<A: Abortable> Abortable for TileSupervisedTask<A> {
    fn abort_task(&self) {
        self.inner.abort_task();
        self.guard.shutdown();
    }

    fn was_aborted(&self) -> bool {
        self.inner.was_aborted() && self.guard.is_stopped()
    }
}

impl<A> Drop for TileSupervisedTask<A> {
    fn drop(&mut self) {
        self.guard.shutdown();
    }
}

#[inline]
fn try_push_half_key(
    to_ack_out: &mut LinkTx<FragDesc>,
    peers: &PeerRegistry,
    previous_hop: OffchainPublicKey,
    maybe_half_key: Option<HalfKey>,
    now_ns: u64,
) -> bool {
    let Some((prev_idx, _)) = peers.register_key(previous_hop) else {
        tracing::error!(%previous_hop, "dropping outgoing ack - no peer id for previous hop");
        return false;
    };
    let (meta, flag) = match maybe_half_key {
        Some(hk) => {
            let mut meta = [0u8; 32];
            let bytes = hk.as_ref();
            let copy_len = bytes.len().min(32);
            meta[..copy_len].copy_from_slice(&bytes[..copy_len]);
            (meta, REAL_HALF_KEY_FLAG)
        }
        None => ([0u8; 32], RANDOM_ACK_FLAG),
    };
    let mut desc = FragDesc::inline(FragKind::HalfKey, now_ns, prev_idx, meta);
    desc.len = flag;
    if to_ack_out.try_push_no_wake(desc).is_err() {
        tracing::error!(%previous_hop, "failed to enqueue outgoing ack onto tile ring");
        false
    } else {
        true
    }
}

#[inline]
fn notify_egress_signal(signal: Option<&Arc<AsyncSignal>>) {
    if let Some(sig) = signal {
        sig.notify();
    }
}

#[inline]
fn record_egress_accepted(peers: &PeerRegistry, counters: &PeerProtocolCounterRegistry, desc: FragDesc) {
    match desc.kind() {
        Some(FragKind::Final) => {
            // Exact `CountOnAccept` semantics: raise the silence judge's total once the mixer or
            // wire sink actually accepts the encoded packet.
            if let Some((peer_key, _)) = peers.get_key_and_peer(desc.peer_idx) {
                counters.get_or_create(&peer_key).record_message_taken();
            }
        }
        Some(FragKind::Forward) => {
            if let Some((peer_key, _)) = peers.get_key_and_peer(desc.peer_idx) {
                counters.get_or_create(&peer_key).record_message_sent();
            }
            #[cfg(all(feature = "telemetry", not(test)))]
            crate::protocol::pipeline::METRIC_PACKET_COUNT.increment(&["forwarded"]);
        }
        Some(FragKind::AckBatch) => {
            #[cfg(all(feature = "telemetry", not(test)))]
            {
                crate::protocol::pipeline::METRIC_SENT_ACKS.increment_by(u64::from(desc.shard_key));
                crate::protocol::pipeline::METRIC_SENT_ACK_BATCHES.increment();
            }
        }
        _ => {}
    }
}

#[cfg(all(feature = "telemetry", not(test)))]
#[inline]
fn record_mixer_queue_metrics(len: usize) {
    hopr_transport_mixer::metrics::METRIC_QUEUE_SIZE.set(len as f64);
    hopr_transport_mixer::metrics::METRIC_MIXER_ANONYMITY_SET.set(std::f64::consts::E * len as f64);
}

#[cfg(all(feature = "telemetry", not(test)))]
#[inline]
fn record_mixer_release_metrics(delay: Duration, max_delay: Duration, metric_delay_window: u64) {
    const WINDOW_MISS_EMA_PACKETS: f64 = 200.0;
    let delay_ms = delay.as_millis() as f64;
    hopr_transport_mixer::metrics::METRIC_MIXER_PACKET_DELAY.observe(delay_ms);
    let weight = 1.0f64 / metric_delay_window.max(1) as f64;
    let prev_avg = hopr_transport_mixer::metrics::METRIC_MIXER_AVERAGE_DELAY.get();
    hopr_transport_mixer::metrics::METRIC_MIXER_AVERAGE_DELAY.set(weight * delay_ms + (1.0f64 - weight) * prev_avg);

    let miss_weight = 1.0f64 / WINDOW_MISS_EMA_PACKETS;
    let sample = if delay > max_delay { 1.0 } else { 0.0 };
    let prev_miss = hopr_transport_mixer::metrics::METRIC_MIXER_WINDOW_MISS_RATIO.get();
    hopr_transport_mixer::metrics::METRIC_MIXER_WINDOW_MISS_RATIO
        .set(miss_weight * sample + (1.0f64 - miss_weight) * prev_miss);
}

struct StageDecodeTile<D, T> {
    name: String,
    decoder: Arc<D>,
    ticket_proc: Arc<T>,
    peers: Arc<PeerRegistry>,
    counters: PeerProtocolCounterRegistry,
    rx_slab: SlabAccess,
    from_net: LinkRx<FragDesc>,
    to_egress: LinkTx<FragDesc>,
    egress_signal: Option<Arc<AsyncSignal>>,
    to_ack_out: LinkTx<FragDesc>,
    free_rx: FreeTx,
    to_app_out: Option<AppOutTx>,
    to_ticket_events: Option<TicketEventTx>,
    to_ack_in: Option<(AckInTx, SharedTileWaker)>,
    pending_ack_in: VecDeque<ProdAckBatchMsg>,
    wire_in_eof: Arc<AtomicBool>,
    active_decodes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    finished: bool,
    batch: [FragDesc; MAX_BATCH],
}

impl<D, T> StageDecodeTile<D, T> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.to_app_out.take();
        self.to_ticket_events.take();
        if let Some((tx, waker)) = self.to_ack_in.take() {
            drop(tx);
            if let Some(w) = waker.get() {
                w.wake_if_parked();
            }
        }
        self.active_decodes.fetch_sub(1, Ordering::AcqRel);
        self.to_ack_out.notify_consumers();
        self.to_egress.notify_consumers();
        notify_egress_signal(self.egress_signal.as_ref());
    }

    fn flush_pending_ack_in(&mut self) -> bool {
        let Some((ref tx, ref waker)) = self.to_ack_in else {
            self.pending_ack_in.clear();
            return true;
        };
        let mut woke = false;
        while let Some(msg) = self.pending_ack_in.pop_front() {
            match tx.try_send(msg) {
                Ok(()) => woke = true,
                Err(crossfire::TrySendError::Full(msg)) => {
                    self.pending_ack_in.push_front(msg);
                    if let Some(w) = waker.get() {
                        w.wake_if_parked();
                    }
                    return false;
                }
                Err(crossfire::TrySendError::Disconnected(_)) => {
                    self.pending_ack_in.clear();
                    return true;
                }
            }
        }
        if woke && let Some(w) = waker.get() {
            w.wake_if_parked();
        }
        true
    }
}

impl<D, T> Tile for StageDecodeTile<D, T>
where
    D: PacketDecoder + Send + Sync + 'static,
    T: UnacknowledgedTicketProcessor + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_net.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        if !self.flush_pending_ack_in() {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns.saturating_add(STALL_POLL_DELAY_NS)),
            };
        }

        let cap = self
            .to_egress
            .available_credits()
            .min(self.to_ack_out.available_credits())
            .min(8);
        if cap == 0 {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
            self.to_ack_out.notify_consumers();
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns.saturating_add(STALL_POLL_DELAY_NS)),
            };
        }

        let n = self.from_net.drain_batch(&mut self.batch[..cap]);
        if n == 0 {
            if self.wire_in_eof.load(Ordering::Acquire) && self.from_net.pending() == 0 {
                self.finish();
                return TickOutcome::Shutdown;
            }
            return TickOutcome::Idle { next_deadline_ns: None };
        }

        let mut egress_pushed = 0u64;
        let mut ack_pushed = 0u64;
        let mut ack_in_pushed = 0u64;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            for idx in 0..n {
                let desc = self.batch[idx];
                let Some((_, sender_peer_id)) = self.peers.get(desc.peer_idx) else {
                    let _ = self.free_rx.try_free(desc.slot_idx);
                    metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                    continue;
                };

                let raw_bytes = {
                    let Ok(slot) = self.rx_slab.try_slot_ref(desc.slot_idx) else {
                        metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    let len = usize::from(desc.len).min(SLOT_SIZE);
                    Bytes::copy_from_slice(&slot[..len])
                };

                let receive_span = tracing::debug_span!(
                    parent: None,
                    "transport.receive",
                    peer = %sender_peer_id,
                    packet_id = crate::trace_context::next_packet_id(),
                    next_hop = tracing::field::Empty,
                    session_id = tracing::field::Empty
                );

                let decode_result = {
                    let _recv_enter = receive_span.enter();
                    tracing::trace!("protocol message in");
                    let decode_span = tracing::debug_span!(parent: &receive_span, "incoming_packet_decode");
                    let _dec_enter = decode_span.enter();
                    self.decoder.decode(sender_peer_id, raw_bytes)
                };

                match decode_result {
                    Ok(IncomingPacket::Forwarded(fwd)) => {
                        let _recv_enter = receive_span.enter();
                        if !receive_span.is_disabled() {
                            receive_span.record("next_hop", fwd.next_hop.to_peerid_str());
                        }
                        let process_span = tracing::debug_span!(parent: &receive_span, "transport.process");
                        let _proc_enter = process_span.enter();

                        let IncomingForwardedPacket {
                            previous_hop,
                            next_hop,
                            data,
                            ack_key_prev_hop,
                            ack_challenge,
                            received_ticket,
                            ..
                        } = *fwd;

                        if let Err(error) =
                            self.ticket_proc
                                .insert_unacknowledged_ticket(&next_hop, ack_challenge, received_ticket)
                        {
                            if T::is_duplicate_ticket_index_error(&error) {
                                tracing::warn!(
                                    previous_hop = previous_hop.to_peerid_str(),
                                    next_hop = next_hop.to_peerid_str(),
                                    %error,
                                    "rejected packet with an already accepted ticket index"
                                );
                            } else {
                                tracing::error!(
                                    previous_hop = previous_hop.to_peerid_str(),
                                    next_hop = next_hop.to_peerid_str(),
                                    %error,
                                    "failed to insert unacknowledged ticket into the ticket processor"
                                );
                            }

                            if let Some(ref tx) = self.to_ticket_events
                                && let Err(send_err) = tx.try_send(TicketEvent::RejectedTicket(
                                    Box::new(*received_ticket.verified_ticket()),
                                    Some(*received_ticket.ticket.verified_issuer()),
                                ))
                            {
                                tracing::error!(
                                    error = %send_err,
                                    "failed to notify rejection of the ticket not accepted by the ticket processor"
                                );
                            }

                            if try_push_half_key(&mut self.to_ack_out, &self.peers, previous_hop, None, now_ns) {
                                ack_pushed += 1;
                            }

                            #[cfg(all(feature = "telemetry", not(test)))]
                            {
                                crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT
                                    .increment(&[crate::protocol::pipeline::unack_rejection_metric_label::<T>(&error)]);
                                crate::protocol::pipeline::METRIC_TICKETS_COUNT.increment(&["rejected"]);
                            }

                            let _ = self.free_rx.try_free(desc.slot_idx);
                            continue;
                        }

                        let Some((next_hop_idx, _)) = self.peers.register_key(next_hop) else {
                            tracing::error!(%next_hop, "failed to forward a packet - no peer id for the next hop");
                            let _ = self.free_rx.try_free(desc.slot_idx);
                            continue;
                        };

                        if data.len() > SLOT_SIZE {
                            tracing::error!(len = data.len(), "forwarded packet exceeds slab slot size");
                            let _ = self.free_rx.try_free(desc.slot_idx);
                            continue;
                        }

                        if let Ok(mut slot) = self.rx_slab.try_slot_mut(desc.slot_idx) {
                            slot[..data.len()].copy_from_slice(&data);
                        } else {
                            let _ = self.free_rx.try_free(desc.slot_idx);
                            metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        let mut fwd_desc = desc;
                        fwd_desc.flags = FragKind::Forward as u16;
                        fwd_desc.len = data.len() as u16;
                        fwd_desc.peer_idx = next_hop_idx;

                        if self.to_egress.try_push_no_wake(fwd_desc).is_err() {
                            let _ = self.free_rx.try_free(desc.slot_idx);
                            metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        egress_pushed += 1;

                        tracing::trace!("acknowledging forwarded packet back");
                        if try_push_half_key(
                            &mut self.to_ack_out,
                            &self.peers,
                            previous_hop,
                            Some(ack_key_prev_hop),
                            now_ns,
                        ) {
                            ack_pushed += 1;
                        }
                    }
                    Ok(IncomingPacket::Final(final_pkt)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        if !receive_span.is_disabled() {
                            receive_span.record("session_id", tracing::field::display(final_pkt.sender));
                        }
                        let process_span = tracing::debug_span!(parent: &receive_span, "transport.process");
                        let _proc_enter = process_span.enter();

                        let IncomingFinalPacket {
                            previous_hop,
                            sender,
                            plain_text,
                            ack_key,
                            info,
                            ..
                        } = *final_pkt;
                        tracing::trace!("incoming final packet");

                        if try_push_half_key(&mut self.to_ack_out, &self.peers, previous_hop, Some(ack_key), now_ns) {
                            ack_pushed += 1;
                        }

                        #[cfg(all(feature = "telemetry", not(test)))]
                        crate::protocol::pipeline::METRIC_PACKET_COUNT.increment(&["received"]);

                        match ApplicationData::try_from(plain_text) {
                            Ok(app_data) => {
                                let app_in = ApplicationDataIn {
                                    data: app_data,
                                    packet_info: IncomingPacketInfo {
                                        signals_from_sender: info.packet_signals,
                                        num_saved_surbs: info.num_surbs,
                                        num_evicted_surbs: info.num_evicted_surbs,
                                        min_return_path_hops: info.min_return_path_hops,
                                        forward_receipt_tag: info.forward_receipt_tag,
                                    },
                                };
                                if let Some(ref tx) = self.to_app_out
                                    && let Err(error) =
                                        tx.try_send(WithContext::new((sender, app_in), receive_span.clone()))
                                {
                                    tracing::error!(%sender, %error, "failed to deliver final packet to application queue");
                                    metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Err(error) => {
                                tracing::error!(%sender, %error, "failed to decode application data");
                            }
                        }
                    }
                    Ok(IncomingPacket::Acknowledgement(ack_pkt)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        let process_span = tracing::debug_span!(parent: &receive_span, "transport.process");
                        let _proc_enter = process_span.enter();

                        let IncomingAcknowledgementPacket {
                            previous_hop,
                            received_acks,
                            ..
                        } = *ack_pkt;
                        tracing::trace!(num_acks = received_acks.len(), "incoming acknowledgements");
                        self.counters
                            .get_or_create(&previous_hop)
                            .record_acks_received(received_acks.len() as u64);

                        if let Some((ref tx, _)) = self.to_ack_in {
                            let msg = ProdAckBatchMsg {
                                peer: previous_hop,
                                acks: received_acks,
                                span: process_span.clone(),
                            };
                            if self.pending_ack_in.is_empty() {
                                match tx.try_send(msg) {
                                    Ok(()) => ack_in_pushed += 1,
                                    Err(crossfire::TrySendError::Full(msg)) => {
                                        self.pending_ack_in.push_back(msg);
                                    }
                                    Err(crossfire::TrySendError::Disconnected(_)) => {}
                                }
                            } else {
                                self.pending_ack_in.push_back(msg);
                            }
                        } else {
                            tracing::trace!(
                                num = received_acks.len(),
                                "received acknowledgements (drained, not processed)"
                            );
                        }
                    }
                    Err(IncomingPacketError::Undecodable(error)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        tracing::trace!(%error, "not sending ack back on undecodable packet - possible adversarial behavior");
                        #[cfg(all(feature = "telemetry", not(test)))]
                        crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT.increment(&["undecodable"]);
                    }
                    Err(IncomingPacketError::Replay(sender)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        tracing::debug!(
                            peer = %sender_peer_id,
                            sender = sender.to_peerid_str(),
                            "not sending ack back on replayed packet"
                        );
                        #[cfg(all(feature = "telemetry", not(test)))]
                        crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT
                            .increment(&[crate::protocol::pipeline::replay_rejection_metric_label()]);
                    }
                    Err(IncomingPacketError::ProcessingError(sender, error)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        tracing::error!(peer = %sender_peer_id, %error, "failed to process the decoded packet");
                        if try_push_half_key(&mut self.to_ack_out, &self.peers, *sender, None, now_ns) {
                            ack_pushed += 1;
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT.increment(&["processing_error"]);
                    }
                    Err(IncomingPacketError::DuplicateTicketIndex(sender, ticket, issuer)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        tracing::warn!(
                            peer = %sender_peer_id,
                            previous_hop = sender.to_peerid_str(),
                            "rejected packet with an already accepted ticket index"
                        );
                        if let Some(ref tx) = self.to_ticket_events
                            && let Err(send_err) = tx.try_send(TicketEvent::RejectedTicket(ticket, Some(issuer)))
                        {
                            tracing::error!(
                                error = %send_err,
                                "failed to notify rejection of the ticket with a duplicate index"
                            );
                        }
                        if try_push_half_key(&mut self.to_ack_out, &self.peers, *sender, None, now_ns) {
                            ack_pushed += 1;
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT
                                .increment(&[crate::protocol::pipeline::duplicate_index_rejection_metric_label()]);
                            crate::protocol::pipeline::METRIC_TICKETS_COUNT.increment(&["rejected"]);
                        }
                    }
                    Err(IncomingPacketError::InvalidTicket(sender, error)) => {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        let _recv_enter = receive_span.enter();
                        tracing::error!(
                            peer = %sender_peer_id,
                            %error,
                            "failed to validate ticket on the received packet"
                        );
                        #[cfg(all(feature = "telemetry", not(test)))]
                        let error_label = error.kind.as_metric_label();
                        if let Some(ref tx) = self.to_ticket_events
                            && let Err(send_err) = tx.try_send(TicketEvent::RejectedTicket(error.ticket, error.issuer))
                        {
                            tracing::error!(error = %send_err, "failed to notify invalid ticket rejection");
                        }
                        if try_push_half_key(&mut self.to_ack_out, &self.peers, *sender, None, now_ns) {
                            ack_pushed += 1;
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            crate::protocol::pipeline::METRIC_VALIDATION_ERRORS.increment(&[error_label]);
                            crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT.increment(&["invalid_ticket"]);
                            crate::protocol::pipeline::METRIC_TICKETS_COUNT.increment(&["rejected"]);
                        }
                    }
                }
            }
        });

        if egress_pushed > 0 {
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
        }
        if ack_pushed > 0 {
            self.to_ack_out.notify_consumers();
        }
        if (ack_in_pushed > 0 || !self.pending_ack_in.is_empty())
            && let Some((_, ref waker)) = self.to_ack_in
            && let Some(w) = waker.get()
        {
            w.wake_if_parked();
        }

        let total_out = egress_pushed + ack_pushed + ack_in_pushed;
        if total_out > 0 {
            metrics.frags_out.fetch_add(total_out, Ordering::Relaxed);
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

struct StageEncodeTile<E, A> {
    name: String,
    encoder: Arc<E>,
    exit_ack_proc: Option<Arc<A>>,
    peers: Arc<PeerRegistry>,
    counters: PeerProtocolCounterRegistry,
    slab: SlabOwner,
    from_app: EncodeReqRx,
    app_waker: SharedTileWaker,
    to_egress: LinkTx<FragDesc>,
    egress_signal: Option<Arc<AsyncSignal>>,
    active_encodes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    finished: bool,
}

impl<E, A> StageEncodeTile<E, A> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.slab.reclaim();
        self.active_encodes.fetch_sub(1, Ordering::AcqRel);
        self.to_egress.notify_consumers();
        notify_egress_signal(self.egress_signal.as_ref());
    }
}

impl<E, A> Tile for StageEncodeTile<E, A>
where
    E: PacketEncoder + Send + Sync + 'static,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        let _ = self.app_waker.set(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let mut processed = 0u32;
        let mut disconnected = false;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            while processed < 8 && self.to_egress.available_credits() > 0 && self.slab.local_free() > 0 {
                let req = match self.from_app.try_recv() {
                    Ok(req) => req,
                    Err(crossfire::TryRecvError::Empty) => break,
                    Err(crossfire::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                };

                let Some(slot_idx) = self.slab.alloc() else {
                    break;
                };

                let encode_span = tracing::debug_span!(
                    parent: &req.span,
                    "transport.encode",
                    peer = tracing::field::Empty
                );
                let active_span = if encode_span.is_disabled() {
                    req.span
                } else {
                    encode_span
                };
                let _entered = active_span.enter();

                hopr_transport_session::counters::ENCODE_STAGE_ENTRIES.fetch_add(1, Ordering::Relaxed);
                let generation = req.data.packet_info.and_then(|info| info.surb_generation);
                let signals = req
                    .data
                    .packet_info
                    .map(|info| info.signals_to_destination)
                    .unwrap_or_default();

                match self
                    .encoder
                    .encode_packet(req.data.data.to_bytes(), req.routing, signals, generation)
                {
                    Ok(packet) => {
                        let Some((next_hop_idx, _)) = self.peers.register_key(packet.next_hop) else {
                            tracing::error!(
                                next_hop = %packet.next_hop,
                                "dropping outgoing packet - no peer id for the next hop"
                            );
                            self.slab.free_local(slot_idx);
                            continue;
                        };
                        if !active_span.is_disabled() {
                            active_span.record("peer", packet.next_hop.to_peerid_str());
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        crate::protocol::pipeline::METRIC_PACKET_COUNT.increment(&["sent"]);

                        // Flush counter only here; `record_message_taken` runs in `egress_out_bridge`
                        // after `wire_out` accepts the packet.
                        self.counters.get_or_create(&packet.next_hop).record_message_encoded();

                        if let Some(ref exit_ack_proc) = self.exit_ack_proc
                            && let Some(encrypted_pix_share) =
                                packet.encrypted_pix_share.filter(|s| !s.partial_share.is_empty())
                        {
                            let spi = encrypted_pix_share.ssa_polynomial_id();
                            if let Err(error) = exit_ack_proc.insert_encrypted_share(
                                &packet.next_hop,
                                packet.ack_challenge,
                                encrypted_pix_share,
                            ) {
                                #[cfg(all(feature = "telemetry", not(test)))]
                                crate::protocol::pipeline::METRIC_SHARE_INSERT_FAILURES.increment();
                                tracing::error!(
                                    ack_challenge = %packet.ack_challenge,
                                    ssa_poly_id = ?spi,
                                    %error,
                                    "failed to insert encrypted share into the exit acknowledgement processor"
                                );
                            } else {
                                tracing::trace!("inserted new encrypted share into the exit acknowledgement processor");
                            }
                        }

                        let pkt_len = packet.data.len();
                        if pkt_len > SLOT_SIZE {
                            tracing::error!(len = pkt_len, "encoded packet exceeds slab slot size");
                            self.slab.free_local(slot_idx);
                            continue;
                        }
                        if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
                            slot[..pkt_len].copy_from_slice(&packet.data);
                        } else {
                            self.slab.free_local(slot_idx);
                            metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        let mut desc =
                            FragDesc::with_slot(self.slab.owner(), slot_idx, pkt_len as u16, FragKind::Final, now_ns);
                        desc.peer_idx = next_hop_idx;
                        if self.to_egress.try_push_no_wake(desc).is_err() {
                            self.slab.free_local(slot_idx);
                            metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                        } else {
                            tracing::trace!("protocol message out");
                            processed += 1;
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, "outgoing packet could not be encoded");
                        self.slab.free_local(slot_idx);
                    }
                }
            }
        });

        if processed > 0 {
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
            metrics.frags_in.fetch_add(u64::from(processed), Ordering::Relaxed);
            metrics.frags_out.fetch_add(u64::from(processed), Ordering::Relaxed);
            if disconnected {
                self.finish();
                return TickOutcome::Shutdown;
            }
            TickOutcome::DidWork(processed)
        } else if disconnected {
            self.finish();
            TickOutcome::Shutdown
        } else if self.to_egress.available_credits() == 0 || self.slab.local_free() == 0 {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
            TickOutcome::Idle {
                next_deadline_ns: Some(now_ns.saturating_add(STALL_POLL_DELAY_NS)),
            }
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

struct StageAckOutTile<E> {
    packet_key: OffchainKeypair,
    encoder: Arc<E>,
    peers: Arc<PeerRegistry>,
    slab: SlabOwner,
    batcher: PeerAckBatcher,
    from_decodes: Vec<LinkRx<FragDesc>>,
    to_egress: LinkTx<FragDesc>,
    egress_signal: Option<Arc<AsyncSignal>>,
    active_decodes: Arc<AtomicUsize>,
    active_ack_outs: Arc<AtomicUsize>,
    pending_batches: VecDeque<AckBatch>,
    eof_drained: bool,
    finished: bool,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    origin: Instant,
    batch: [FragDesc; MAX_BATCH],
}

impl<E> StageAckOutTile<E> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.slab.reclaim();
        self.active_ack_outs.fetch_sub(1, Ordering::AcqRel);
        self.to_egress.notify_consumers();
        notify_egress_signal(self.egress_signal.as_ref());
    }
}

impl<E: PacketEncoder> StageAckOutTile<E> {
    fn emit_batch(
        &mut self,
        peer: OffchainPublicKey,
        acks: Vec<WithContext<VerifiedAcknowledgement>>,
        now_ns: u64,
    ) -> bool {
        let Some((peer_idx, _)) = self.peers.register_key(peer) else {
            tracing::error!(%peer, "dropping acknowledgements - no peer id for the destination");
            return false;
        };
        let Some(slot_idx) = self.slab.alloc() else {
            return false;
        };
        let verified: Vec<VerifiedAcknowledgement> = acks.into_iter().map(|w| w.value).collect();
        let ack_count = u16::try_from(verified.len()).unwrap_or(u16::MAX);
        match self.encoder.encode_acknowledgements(&verified, &peer) {
            Ok(pkt) => {
                let len = pkt.data.len();
                if len > SLOT_SIZE {
                    tracing::error!(len, "encoded ack packet exceeds slab slot size");
                    self.slab.free_local(slot_idx);
                    return false;
                }
                if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
                    slot[..len].copy_from_slice(&pkt.data);
                } else {
                    self.slab.free_local(slot_idx);
                    return false;
                }
                let mut desc = FragDesc::with_slot(self.slab.owner(), slot_idx, len as u16, FragKind::AckBatch, now_ns);
                desc.peer_idx = peer_idx;
                desc.shard_key = ack_count;
                if self.to_egress.try_push_no_wake(desc).is_err() {
                    self.slab.free_local(slot_idx);
                    return false;
                }
                tracing::trace!("acknowledgements out");
                true
            }
            Err(error) => {
                tracing::error!(%error, "failed to encode acknowledgements");
                self.slab.free_local(slot_idx);
                false
            }
        }
    }
}

impl<E> Tile for StageAckOutTile<E>
where
    E: PacketEncoder + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        "ack_out"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        for rx in &self.from_decodes {
            rx.attach_waker(Arc::clone(waker));
        }
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let now_inst = self.origin + Duration::from_nanos(now_ns);
        let mut ingested = 0u64;
        let mut flushed = 0u64;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            for idx in 0..self.from_decodes.len() {
                let n = self.from_decodes[idx].drain_batch(&mut self.batch);
                for i in 0..n {
                    let desc = self.batch[i];
                    let Some((peer_key, _)) = self.peers.get_key_and_peer(desc.peer_idx) else {
                        continue;
                    };
                    let ack = if desc.len == REAL_HALF_KEY_FLAG {
                        match HalfKey::try_from(desc.meta.as_slice()) {
                            Ok(hk) => VerifiedAcknowledgement::new(hk, &self.packet_key),
                            Err(_) => VerifiedAcknowledgement::random(&self.packet_key),
                        }
                    } else {
                        VerifiedAcknowledgement::random(&self.packet_key)
                    };
                    if let Some(batch) =
                        self.batcher
                            .push(peer_key, WithContext::new(ack, tracing::Span::none()), now_inst)
                    {
                        self.pending_batches.push_back(batch);
                    }
                    ingested += 1;
                }
            }

            while let Some(batch) = self.batcher.pop_expired(now_inst) {
                self.pending_batches.push_back(batch);
            }

            if !self.eof_drained
                && self.active_decodes.load(Ordering::Acquire) == 0
                && self.from_decodes.iter().all(|rx| rx.pending() == 0)
            {
                self.eof_drained = true;
                self.pending_batches.extend(self.batcher.drain_all());
            }

            while self.to_egress.available_credits() > 0 && self.slab.local_free() > 0 {
                let Some((flush_peer, batch)) = self.pending_batches.pop_front() else {
                    break;
                };
                if self.emit_batch(flush_peer, batch, now_ns) {
                    flushed += 1;
                }
            }
        });

        if flushed > 0 {
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
            metrics.frags_out.fetch_add(flushed, Ordering::Relaxed);
        }
        if ingested > 0 {
            metrics.frags_in.fetch_add(ingested, Ordering::Relaxed);
        }

        if self.eof_drained && self.pending_batches.is_empty() {
            self.finish();
            return TickOutcome::Shutdown;
        }

        if !self.pending_batches.is_empty() {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            self.to_egress.notify_consumers();
            notify_egress_signal(self.egress_signal.as_ref());
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns.saturating_add(STALL_POLL_DELAY_NS)),
            };
        }

        if ingested > 0 || flushed > 0 {
            TickOutcome::DidWork((ingested + flushed) as u32)
        } else {
            let next_deadline_ns = self.batcher.next_deadline().map(|d| {
                let rem = d.saturating_duration_since(now_inst);
                now_ns.saturating_add(u64::try_from(rem.as_nanos()).unwrap_or(u64::MAX))
            });
            TickOutcome::Idle { next_deadline_ns }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

struct StageTicketTile<T, A> {
    ticket_proc: Arc<T>,
    exit_ack_proc: Arc<A>,
    from_decodes: Vec<AckInRx>,
    disconnected: Vec<bool>,
    to_ticket_events: Option<TicketEventTx>,
    to_ssa_events: Option<SsaEventTx>,
    waker: SharedTileWaker,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    finished: bool,
}

impl<T, A> StageTicketTile<T, A> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.to_ticket_events.take();
        self.to_ssa_events.take();
    }
}

impl<T, A> Tile for StageTicketTile<T, A>
where
    T: UnacknowledgedTicketProcessor + Send + Sync + 'static,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        "ticket"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        let _ = self.waker.set(Arc::clone(waker));
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let mut processed = 0u64;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            for (idx, rx) in self.from_decodes.iter_mut().enumerate() {
                if self.disconnected[idx] {
                    continue;
                }
                let mut count = 0usize;
                while count < 16 {
                    let msg = match rx.try_recv() {
                        Ok(msg) => msg,
                        Err(crossfire::TryRecvError::Empty) => break,
                        Err(crossfire::TryRecvError::Disconnected) => {
                            self.disconnected[idx] = true;
                            break;
                        }
                    };

                    if msg.acks.is_empty() {
                        count += 1;
                        continue;
                    }

                    let ack_len = msg.acks.len() as u64;
                    let ack_span = tracing::debug_span!(parent: &msg.span, "incoming_ack_batch");
                    let _entered = ack_span.enter();
                    tracing::trace!(num = msg.acks.len(), "received acknowledgements");

                    let run_exit = self.exit_ack_proc.has_pending_shares(&msg.peer);
                    let (ticket_result, exit_acks) = if run_exit {
                        let res = self.ticket_proc.acknowledge_tickets(msg.peer, msg.acks.clone());
                        (res, Some(msg.acks))
                    } else {
                        let res = self.ticket_proc.acknowledge_tickets(msg.peer, msg.acks);
                        (res, None)
                    };

                    match ticket_result {
                        Ok(resolutions) if !resolutions.is_empty() => {
                            for resolution in resolutions {
                                match resolution {
                                    ResolvedAcknowledgement::RelayingWin(redeemable) => {
                                        tracing::trace!("received ack for a winning ticket");
                                        #[cfg(all(feature = "telemetry", not(test)))]
                                        {
                                            crate::protocol::pipeline::METRIC_RECEIVED_ACKS.increment(&["true"]);
                                            crate::protocol::pipeline::METRIC_TICKETS_COUNT.increment(&["winning"]);
                                        }
                                        if let Some(ref tx) = self.to_ticket_events
                                            && let Err(error) = tx.try_send(TicketEvent::WinningTicket(redeemable))
                                        {
                                            tracing::error!(%error, "failed to notify winning ticket resolution");
                                        }
                                    }
                                    ResolvedAcknowledgement::RelayingLoss(_) => {
                                        tracing::trace!("received ack for a losing ticket");
                                        #[cfg(all(feature = "telemetry", not(test)))]
                                        {
                                            crate::protocol::pipeline::METRIC_RECEIVED_ACKS.increment(&["true"]);
                                            crate::protocol::pipeline::METRIC_TICKETS_COUNT.increment(&["losing"]);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(_) => {
                            tracing::debug!("acknowledgement batch could not acknowledge any ticket");
                        }
                        Err(TicketAcknowledgementError::UnexpectedAcknowledgement) => {
                            tracing::trace!("received unexpected acknowledgement");
                        }
                        Err(error) => {
                            tracing::error!(%error, "failed to acknowledge ticket");
                        }
                    }

                    if let Some(acks_for_exit) = exit_acks {
                        match self.exit_ack_proc.acknowledge_shares(msg.peer, acks_for_exit) {
                            Ok(ssa_resolutions) if !ssa_resolutions.is_empty() => {
                                if let Some(ref tx) = self.to_ssa_events {
                                    for res in ssa_resolutions {
                                        if let Err(error) = tx.try_send(res) {
                                            tracing::error!(peer = %msg.peer, %error, "failed to send pix resolution");
                                        }
                                    }
                                }
                            }
                            Ok(_) => {
                                tracing::trace!(peer = %msg.peer, "empty pix share resolution batch");
                            }
                            Err(ref error) if self.exit_ack_proc.is_expected_error(error) => {
                                tracing::trace!(peer = %msg.peer, %error, "pix share acknowledgement skipped");
                            }
                            Err(error) => {
                                tracing::error!(peer = %msg.peer, %error, "pix share acknowledgement failed");
                            }
                        }
                    }

                    processed += ack_len;
                    count += 1;
                }
            }
        });

        if processed > 0 {
            metrics.frags_in.fetch_add(processed, Ordering::Relaxed);
            metrics.frags_out.fetch_add(processed, Ordering::Relaxed);
            TickOutcome::DidWork(processed as u32)
        } else if self.disconnected.iter().all(|&d| d) {
            self.finish();
            TickOutcome::Shutdown
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

struct StageExitShareTile<A> {
    exit_ack_proc: Arc<A>,
    from_decodes: Vec<AckInRx>,
    disconnected: Vec<bool>,
    to_ssa_events: Option<SsaEventTx>,
    waker: SharedTileWaker,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    finished: bool,
}

impl<A> StageExitShareTile<A> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.to_ssa_events.take();
    }
}

impl<A> Tile for StageExitShareTile<A>
where
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        "exit_share"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        let _ = self.waker.set(Arc::clone(waker));
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let mut processed = 0u64;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            for (idx, rx) in self.from_decodes.iter_mut().enumerate() {
                if self.disconnected[idx] {
                    continue;
                }
                let mut count = 0usize;
                while count < 16 {
                    let msg = match rx.try_recv() {
                        Ok(msg) => msg,
                        Err(crossfire::TryRecvError::Empty) => break,
                        Err(crossfire::TryRecvError::Disconnected) => {
                            self.disconnected[idx] = true;
                            break;
                        }
                    };

                    let ack_len = msg.acks.len() as u64;
                    let ack_span = tracing::debug_span!(parent: &msg.span, "incoming_ack_batch");
                    let _entered = ack_span.enter();
                    tracing::trace!(num = msg.acks.len(), "received acknowledgements");

                    if !self.exit_ack_proc.has_pending_shares(&msg.peer) {
                        tracing::trace!("no pending pix shares, skipping acknowledgement");
                        processed += ack_len.max(1);
                        count += 1;
                        continue;
                    }

                    match self.exit_ack_proc.acknowledge_shares(msg.peer, msg.acks) {
                        Ok(ssa_resolutions) => {
                            if let Some(ref tx) = self.to_ssa_events {
                                for res in ssa_resolutions {
                                    if let Err(error) = tx.try_send(res) {
                                        tracing::error!(peer = %msg.peer, %error, "failed to send pix resolution");
                                    }
                                }
                            }
                        }
                        Err(ref error) if self.exit_ack_proc.is_expected_error(error) => {
                            tracing::debug!(peer = %msg.peer, %error, "expected error while acknowledging pix share");
                        }
                        Err(error) => {
                            tracing::error!(peer = %msg.peer, %error, "failed to acknowledge pix share");
                        }
                    }

                    processed += ack_len.max(1);
                    count += 1;
                }
            }
        });

        if processed > 0 {
            metrics.frags_in.fetch_add(processed, Ordering::Relaxed);
            metrics.frags_out.fetch_add(processed, Ordering::Relaxed);
            TickOutcome::DidWork(processed as u32)
        } else if self.disconnected.iter().all(|&d| d) {
            self.finish();
            TickOutcome::Shutdown
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

/// Stage 3B single-owner Poisson virtual-clock mixing tile running directly inside the tile
/// topology with strict priority across separate SPSC input rings (acks > encode > decode).
struct StageMixTile {
    params: pool::PoissonParams,
    #[cfg_attr(not(all(feature = "telemetry", not(test))), allow(dead_code))]
    max_delay: Duration,
    #[cfg_attr(not(all(feature = "telemetry", not(test))), allow(dead_code))]
    metric_delay_window: u64,
    vclock: pool::VirtualClock,
    entries: Vec<pool::Entry<FragDesc>>,
    released: Vec<(Duration, FragDesc)>,
    pending_released: VecDeque<FragDesc>,
    from_ack_out: LinkRx<FragDesc>,
    from_encodes: Vec<LinkRx<FragDesc>>,
    from_decodes: Vec<LinkRx<FragDesc>>,
    to_peer_egress: LinkTx<FragDesc>,
    peers: Arc<PeerRegistry>,
    counters: PeerProtocolCounterRegistry,
    active_decodes: Arc<AtomicUsize>,
    active_encodes: Arc<AtomicUsize>,
    active_ack_outs: Arc<AtomicUsize>,
    mix_eof: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    origin: Instant,
    finished: bool,
    batch: [FragDesc; MAX_BATCH],
}

impl StageMixTile {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mixer_cfg: &MixerConfig,
        total_slab_slots: usize,
        from_ack_out: LinkRx<FragDesc>,
        from_encodes: Vec<LinkRx<FragDesc>>,
        from_decodes: Vec<LinkRx<FragDesc>>,
        to_peer_egress: LinkTx<FragDesc>,
        peers: Arc<PeerRegistry>,
        counters: PeerProtocolCounterRegistry,
        active_decodes: Arc<AtomicUsize>,
        active_encodes: Arc<AtomicUsize>,
        active_ack_outs: Arc<AtomicUsize>,
        mix_eof: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        dispatch: tracing::Dispatch,
    ) -> Self {
        let origin = Instant::now();
        let params = pool::PoissonParams::from_mixer(mixer_cfg);
        let max_delay = match mixer_cfg.mixer_type {
            MixerType::Poisson(poisson) => poisson.max_delay,
            #[allow(unreachable_patterns)]
            _ => Duration::ZERO,
        };
        let prealloc = params.capacity().min(total_slab_slots.max(16));
        Self {
            params,
            max_delay,
            metric_delay_window: mixer_cfg.metric_delay_window(),
            vclock: pool::VirtualClock::new(origin),
            entries: Vec::with_capacity(prealloc),
            released: Vec::with_capacity(prealloc.min(256)),
            pending_released: VecDeque::new(),
            from_ack_out,
            from_encodes,
            from_decodes,
            to_peer_egress,
            peers,
            counters,
            active_decodes,
            active_encodes,
            active_ack_outs,
            mix_eof,
            stop,
            dispatch,
            origin,
            finished: false,
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.mix_eof.store(true, Ordering::Release);
        self.to_peer_egress.notify_consumers();
    }

    fn enqueue_batch(&mut self, count: usize, now_inst: Instant) -> (u64, u64) {
        let mut accepted = 0u64;
        let mut dropped = 0u64;
        for i in 0..count {
            let desc = self.batch[i];
            if pool::enqueue(
                &mut self.entries,
                &mut self.vclock,
                &self.params,
                now_inst,
                now_inst,
                desc,
            )
            .is_ok()
            {
                record_egress_accepted(&self.peers, &self.counters, desc);
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        (accepted, dropped)
    }
}

impl Tile for StageMixTile {
    fn name(&self) -> &str {
        "mix"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_ack_out.attach_waker(Arc::clone(waker));
        for rx in &self.from_encodes {
            rx.attach_waker(Arc::clone(waker));
        }
        for rx in &self.from_decodes {
            rx.attach_waker(Arc::clone(waker));
        }
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let now_inst = self.origin + Duration::from_nanos(now_ns);
        let mut ingested = 0u64;
        let mut sent = 0u64;
        let mut dropped = 0u64;
        let dispatch = self.dispatch.clone();

        let earliest = tracing::dispatcher::with_default(&dispatch, || {
            // Strict priority drain: 1) ack batches, 2) originated packets, 3) relayed packets.
            let free_ack = self.params.capacity().saturating_sub(self.entries.len());
            if free_ack > 0 {
                let n = self
                    .from_ack_out
                    .drain_batch(&mut self.batch[..free_ack.min(MAX_BATCH)]);
                let (a, d) = self.enqueue_batch(n, now_inst);
                ingested += a;
                dropped += d;
            }

            for idx in 0..self.from_encodes.len() {
                let free = self.params.capacity().saturating_sub(self.entries.len());
                if free == 0 {
                    break;
                }
                let n = self.from_encodes[idx].drain_batch(&mut self.batch[..free.min(MAX_BATCH)]);
                let (a, d) = self.enqueue_batch(n, now_inst);
                ingested += a;
                dropped += d;
            }

            for idx in 0..self.from_decodes.len() {
                let free = self.params.capacity().saturating_sub(self.entries.len());
                if free == 0 {
                    break;
                }
                let n = self.from_decodes[idx].drain_batch(&mut self.batch[..free.min(MAX_BATCH)]);
                let (a, d) = self.enqueue_batch(n, now_inst);
                ingested += a;
                dropped += d;
            }

            // Flush any previously released descriptors before sweeping new ones so backpressure
            // never re-samples mixer delay.
            while self.to_peer_egress.available_credits() > 0 {
                let Some(desc) = self.pending_released.pop_front() else {
                    break;
                };
                match self.to_peer_egress.try_push_no_wake(desc) {
                    Ok(_) => sent += 1,
                    Err(PushError::Full(item)) => {
                        self.pending_released.push_front(item);
                        break;
                    }
                    Err(PushError::Dropped) => dropped += 1,
                }
            }

            if !self.pending_released.is_empty() {
                return None;
            }

            let earliest = pool::sweep(
                &mut self.entries,
                &mut self.vclock,
                &self.params,
                now_inst,
                &mut self.released,
            );

            #[cfg(all(feature = "telemetry", not(test)))]
            record_mixer_queue_metrics(self.entries.len());

            for (delay, desc) in self.released.drain(..) {
                tracing::trace!(delay_ms = delay.as_millis() as u64, "tile mixer released packet");
                #[cfg(all(feature = "telemetry", not(test)))]
                record_mixer_release_metrics(delay, self.max_delay, self.metric_delay_window);

                match self.to_peer_egress.try_push_no_wake(desc) {
                    Ok(_) => sent += 1,
                    Err(PushError::Full(item)) => self.pending_released.push_back(item),
                    Err(PushError::Dropped) => dropped += 1,
                }
            }

            earliest
        });

        if sent > 0 {
            self.to_peer_egress.notify_consumers();
            metrics.frags_out.fetch_add(sent, Ordering::Relaxed);
        }
        if ingested > 0 {
            metrics.frags_in.fetch_add(ingested, Ordering::Relaxed);
        }
        if dropped > 0 {
            metrics.drops_backpressure.fetch_add(dropped, Ordering::Relaxed);
        }

        let all_upstreams_done = self.active_decodes.load(Ordering::Acquire) == 0
            && self.active_encodes.load(Ordering::Acquire) == 0
            && self.active_ack_outs.load(Ordering::Acquire) == 0;
        if all_upstreams_done
            && self.entries.is_empty()
            && self.pending_released.is_empty()
            && self.from_ack_out.pending() == 0
            && self.from_encodes.iter().all(|rx| rx.pending() == 0)
            && self.from_decodes.iter().all(|rx| rx.pending() == 0)
        {
            self.finish();
            return TickOutcome::Shutdown;
        }

        if !self.pending_released.is_empty() {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            self.to_peer_egress.notify_consumers();
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns.saturating_add(STALL_POLL_DELAY_NS)),
            };
        }

        if ingested > 0 || sent > 0 {
            TickOutcome::DidWork((ingested + sent) as u32)
        } else if self.entries.is_empty() {
            TickOutcome::Idle { next_deadline_ns: None }
        } else {
            let wait = pool::next_wake(earliest, &self.vclock, &self.params);
            let wake_ns = now_ns.saturating_add(u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX));
            TickOutcome::Idle {
                next_deadline_ns: Some(wake_ns),
            }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

/// Stage 3B per-peer egress demux tile pushing directly into each peer's bounded `DropNewest`
/// stream channel without a shared Tokio drain task and returning slab slots immediately.
struct StagePerPeerEgressTile {
    from_mix: LinkRx<FragDesc>,
    slabs_by_owner: Vec<(u16, SlabAccess)>,
    free_by_owner: Vec<(u16, FreeTx)>,
    peers: Arc<PeerRegistry>,
    peer_egress: Option<TilePeerEgress<Bytes>>,
    peer_routes: Vec<Option<PeerSink<Bytes>>>,
    last_inbound_epoch: u64,
    mix_eof: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    dispatch: tracing::Dispatch,
    finished: bool,
    batch: [FragDesc; MAX_BATCH],
}

impl StagePerPeerEgressTile {
    #[allow(clippy::too_many_arguments)]
    fn new(
        from_mix: LinkRx<FragDesc>,
        slabs_by_owner: Vec<(u16, SlabAccess)>,
        free_by_owner: Vec<(u16, FreeTx)>,
        peers: Arc<PeerRegistry>,
        peer_egress: TilePeerEgress<Bytes>,
        mix_eof: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        dispatch: tracing::Dispatch,
    ) -> Self {
        let last_inbound_epoch = peer_egress.inbound_epoch();
        Self {
            from_mix,
            slabs_by_owner,
            free_by_owner,
            peers,
            peer_egress: Some(peer_egress),
            peer_routes: Vec::with_capacity(64),
            last_inbound_epoch,
            mix_eof,
            stop,
            dispatch,
            finished: false,
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }

    #[inline]
    fn return_slot(&mut self, owner: u16, slot_idx: u32) {
        if let Some((_, free_tx)) = self.free_by_owner.iter_mut().find(|(id, _)| *id == owner) {
            let _ = free_tx.try_free(slot_idx);
        }
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.peer_routes.clear();
        self.peer_egress.take();
    }
}

impl Tile for StagePerPeerEgressTile {
    fn name(&self) -> &str {
        "net_egress"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Acquire) {
            self.finish();
            return TickOutcome::Shutdown;
        }

        let n = self.from_mix.drain_batch(&mut self.batch);
        if n == 0 {
            if self.mix_eof.load(Ordering::Acquire) && self.from_mix.pending() == 0 {
                self.finish();
                return TickOutcome::Shutdown;
            }
            return TickOutcome::Idle { next_deadline_ns: None };
        }

        let mut sent = 0u64;
        let mut dropped = 0u64;
        let dispatch = self.dispatch.clone();

        tracing::dispatcher::with_default(&dispatch, || {
            let Some(hub) = self.peer_egress.clone() else {
                for i in 0..n {
                    let desc = self.batch[i];
                    self.return_slot(desc.slab_owner, desc.slot_idx);
                }
                dropped += n as u64;
                return;
            };

            let epoch = hub.inbound_epoch();
            if epoch != self.last_inbound_epoch {
                self.peer_routes.clear();
                self.last_inbound_epoch = epoch;
            }

            for i in 0..n {
                let desc = self.batch[i];
                let Some((_, peer_id)) = self.peers.get(desc.peer_idx) else {
                    self.return_slot(desc.slab_owner, desc.slot_idx);
                    dropped += 1;
                    continue;
                };

                let route_idx = desc.peer_idx as usize;
                if route_idx >= self.peer_routes.len() {
                    self.peer_routes.resize_with(route_idx + 1, || None);
                }
                // Re-resolve immediately when a cached sink disconnected (e.g., StallGuardSink
                // evicted a stalled pump while its channel was still full, where `is_full()` alone
                // remains true).
                let sink = match self.peer_routes[route_idx] {
                    Some(ref cached) if !cached.is_disconnected() => cached.clone(),
                    Some(ref stale) => {
                        hub.invalidate_if_same(&peer_id, stale.token());
                        let resolved = hub.get_or_open_peer(peer_id);
                        self.peer_routes[route_idx] = Some(resolved.clone());
                        resolved
                    }
                    None => {
                        let resolved = hub.get_or_open_peer(peer_id);
                        self.peer_routes[route_idx] = Some(resolved.clone());
                        resolved
                    }
                };

                // Fast DropNewest check before allocating `Bytes` so a stalled peer triggers
                // zero heap allocations and immediately frees its slab slot.
                if sink.is_full() && !sink.is_disconnected() {
                    self.return_slot(desc.slab_owner, desc.slot_idx);
                    crate::protocol::stream::record_ring_buffer_dropped();
                    tracing::debug!(%peer_id, "tile per-peer egress queue full; dropping newest packet");
                    dropped += 1;
                    continue;
                }

                let payload = self
                    .slabs_by_owner
                    .iter()
                    .find(|(owner, _)| *owner == desc.slab_owner)
                    .and_then(|(_, slab)| {
                        let slot = slab.try_slot_ref(desc.slot_idx).ok()?;
                        let len = usize::from(desc.len).min(SLOT_SIZE);
                        Some(Bytes::copy_from_slice(&slot[..len]))
                    });
                self.return_slot(desc.slab_owner, desc.slot_idx);

                let Some(bytes) = payload else {
                    dropped += 1;
                    continue;
                };

                match sink.try_send(bytes) {
                    Ok(()) => sent += 1,
                    Err(crossfire::TrySendError::Full(_)) => {
                        crate::protocol::stream::record_ring_buffer_dropped();
                        tracing::debug!(%peer_id, "tile per-peer egress queue full; dropping newest packet");
                        dropped += 1;
                    }
                    Err(crossfire::TrySendError::Disconnected(bytes)) => {
                        tracing::debug!(%peer_id, "tile per-peer sink disconnected; invalidating and reopening");
                        hub.invalidate_if_same(&peer_id, sink.token());
                        let fresh = hub.get_or_open_peer(peer_id);
                        self.peer_routes[route_idx] = Some(fresh.clone());
                        match fresh.try_send(bytes) {
                            Ok(()) => sent += 1,
                            Err(crossfire::TrySendError::Full(_)) => {
                                crate::protocol::stream::record_ring_buffer_dropped();
                                dropped += 1;
                            }
                            Err(crossfire::TrySendError::Disconnected(_)) => {
                                hub.invalidate_if_same(&peer_id, fresh.token());
                                self.peer_routes[route_idx] = None;
                                dropped += 1;
                            }
                        }
                    }
                }
            }
        });

        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        if sent > 0 {
            metrics.frags_out.fetch_add(sent, Ordering::Relaxed);
        }
        if dropped > 0 {
            metrics.drops_backpressure.fetch_add(dropped, Ordering::Relaxed);
        }
        TickOutcome::DidWork(n as u32)
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.finish();
    }
}

/// Runs the tile-based packet pipeline behind [`crate::protocol::PacketPipelineBuilder`].
///
/// When `fused_egress` is `Some`, Stage 3B wires `StageMixTile` and `StagePerPeerEgressTile`
/// directly into the tile topology, bypassing `egress_out_bridge`, `MixerForwarder`, and the
/// shared Tokio egress drain task.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_tile_packet_pipeline<WIn, WOut, A, C, D, T, TEvt, SEvt, AppOut, AppIn>(
    node_type: NodeType,
    packet_key: OffchainKeypair,
    wire_msg: (WOut, WIn),
    codec: (C, D),
    ticket_proc: T,
    exit_ack_proc: A,
    ticket_events: TEvt,
    ssa_events: SEvt,
    cfg: PacketPipelineConfig,
    tile_cfg: TilePipelineConfig,
    api: (AppOut, AppIn),
    counters: PeerProtocolCounterRegistry,
    fused_egress: Option<FusedTileEgress>,
) -> AbortableList<PacketPipelineProcesses>
where
    WOut: futures::Sink<(PeerId, Bytes)> + Clone + Unpin + Send + 'static,
    WOut::Error: std::error::Error,
    WIn: futures::Stream<Item = (PeerId, Bytes)> + Send + 'static,
    C: PacketEncoder + Sync + Send + 'static,
    D: PacketDecoder + Sync + Send + 'static,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
    T: UnacknowledgedTicketProcessor + Sync + Send + 'static,
    SEvt: futures::Sink<HoprShareResolution> + Clone + Unpin + Send + 'static,
    SEvt::Error: std::error::Error,
    TEvt: futures::Sink<TicketEvent> + Clone + Unpin + Send + 'static,
    TEvt::Error: std::error::Error,
    AppOut: futures::Sink<(HoprPseudonym, ApplicationDataIn)> + Send + 'static,
    AppOut::Error: std::error::Error,
    AppIn: futures::Stream + Send + 'static,
    AppIn::Item: Into<WithContext<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>> + Send,
{
    let available_parallelism = std::thread::available_parallelism().ok().map(|n| n.get()).unwrap_or(1);
    let plan = resolve_topology_plan(node_type, tile_cfg, available_parallelism);

    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let peers = Arc::new(PeerRegistry::with_capacity(64));
    let encoder = Arc::new(codec.0);
    let decoder = Arc::new(codec.1);
    let ticket_proc = Arc::new(ticket_proc);
    let exit_ack_proc = Arc::new(exit_ack_proc);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let wire_in_eof = Arc::new(AtomicBool::new(false));
    let active_decodes = Arc::new(AtomicUsize::new(plan.decode_tiles));
    let active_encodes = Arc::new(AtomicUsize::new(plan.encode_tiles));
    let active_ack_outs = Arc::new(AtomicUsize::new(1));
    let egress_signal = fused_egress.is_none().then(|| Arc::new(AsyncSignal::default()));

    let mut topo = TopologyBuilder::new(tile_cfg.memory_profile.into_tile_profile());

    // Pre-allocate slabs and track SlabAccess + FreeTx for egress_out_bridge.
    let mut slabs_by_owner: Vec<(u16, SlabAccess)> = Vec::with_capacity(2 + plan.encode_tiles);
    let mut free_by_owner: Vec<(u16, FreeTx)> = Vec::with_capacity(2 + plan.encode_tiles);

    let net_rx_owner_id = SlabOwnerId(0);
    let (mut net_rx_slab, net_rx_access) = topo
        .add_slab(net_rx_owner_id, plan.net_slab_slots)
        .expect("net_rx_slab must fit within TileMemoryProfile budget");
    let net_rx_egress_free = net_rx_slab
        .add_return_ring("egress_bridge", plan.net_slab_slots)
        .expect("net_rx egress return ring");
    slabs_by_owner.push((net_rx_owner_id.0, net_rx_access.clone()));
    free_by_owner.push((net_rx_owner_id.0, net_rx_egress_free));

    let ack_owner_id = SlabOwnerId(1);
    let (mut ack_slab, ack_access) = topo
        .add_slab(ack_owner_id, plan.ack_slab_slots)
        .expect("ack_out_slab must fit within TileMemoryProfile budget");
    let ack_egress_free = ack_slab
        .add_return_ring("egress_bridge", plan.ack_slab_slots)
        .expect("ack egress return ring");
    slabs_by_owner.push((ack_owner_id.0, ack_access));
    free_by_owner.push((ack_owner_id.0, ack_egress_free));

    // Async boundary channels for events_out_bridge.
    let (app_out_tx, app_out_rx) = crossfire::mpsc::bounded_async::<AppOutMsg>(APP_OUT_CHANNEL_CAPACITY);
    let (ticket_events_tx, ticket_events_rx) =
        crossfire::mpsc::bounded_async::<TicketEvent>(TICKET_EVENTS_CHANNEL_CAPACITY);
    let (ssa_events_tx, ssa_events_rx) =
        crossfire::mpsc::bounded_async::<HoprShareResolution>(SSA_EVENTS_CHANNEL_CAPACITY);

    let ack_in_cap = cfg.ack_config.ticket_ack_buffer_size.max(16);
    let ack_in_waker: SharedTileWaker = Arc::new(OnceLock::new());
    let mut ack_in_rxs: Vec<AckInRx> = Vec::new();

    // Wire-in -> DecodeTile[0..D] rings and DecodeTile -> AckOut / Egress rings.
    let mut wire_to_decodes: Vec<LinkTx<FragDesc>> = Vec::with_capacity(plan.decode_tiles);
    let mut decode_to_ack_rxs: Vec<LinkRx<FragDesc>> = Vec::with_capacity(plan.decode_tiles);
    let mut decode_to_egress_rxs: Vec<LinkRx<FragDesc>> = Vec::with_capacity(plan.decode_tiles);

    let ack_ring_depth = cfg
        .ack_config
        .ack_out_buffer_size
        .next_power_of_two()
        .clamp(16, plan.ring_depth);

    for d in 0..plan.decode_tiles {
        let (to_dec_tx, from_net_rx) = topo
            .add_spsc_link::<FragDesc>(&format!("wire_to_decode_{d}"), plan.ring_depth, LinkPolicy::Reliable)
            .expect("wire_to_decode link");
        let (to_egress_tx, from_dec_egress_rx) = topo
            .add_spsc_link::<FragDesc>(&format!("decode_{d}_to_egress"), plan.ring_depth, LinkPolicy::Reliable)
            .expect("decode_to_egress link");
        let (to_ack_tx, from_dec_ack_rx) = topo
            .add_spsc_link::<FragDesc>(&format!("decode_{d}_to_ack"), ack_ring_depth, LinkPolicy::Reliable)
            .expect("decode_to_ack link");
        let free_rx = net_rx_slab
            .add_return_ring(&format!("decode_{d}"), plan.net_slab_slots)
            .expect("decode return ring");

        let to_ack_in = if node_type != NodeType::Entry {
            let (tx, rx) = crossfire::spsc::bounded_blocking::<ProdAckBatchMsg>(ack_in_cap);
            ack_in_rxs.push(rx);
            Some((tx, Arc::clone(&ack_in_waker)))
        } else {
            None
        };

        let tile = StageDecodeTile {
            name: format!("decode_{d}"),
            decoder: Arc::clone(&decoder),
            ticket_proc: Arc::clone(&ticket_proc),
            peers: Arc::clone(&peers),
            counters: counters.clone(),
            rx_slab: net_rx_access.clone(),
            from_net: from_net_rx,
            to_egress: to_egress_tx,
            egress_signal: egress_signal.clone(),
            to_ack_out: to_ack_tx,
            free_rx,
            to_app_out: Some(app_out_tx.clone()),
            to_ticket_events: (node_type == NodeType::Relay).then(|| ticket_events_tx.clone()),
            to_ack_in,
            pending_ack_in: VecDeque::new(),
            wire_in_eof: Arc::clone(&wire_in_eof),
            active_decodes: Arc::clone(&active_decodes),
            stop: Arc::clone(&stop_flag),
            dispatch: dispatch.clone(),
            finished: false,
            batch: [FragDesc::default(); MAX_BATCH],
        };

        let placement = if plan.pin_cores {
            Placement::Dedicated { core: Some(d) }
        } else if plan.single_cooperative_group {
            Placement::CooperativeGroup(0)
        } else {
            Placement::CooperativeGroup(u8::try_from(d).unwrap_or(u8::MAX))
        };
        topo.add_tile(tile, placement).expect("register decode tile");

        wire_to_decodes.push(to_dec_tx);
        decode_to_ack_rxs.push(from_dec_ack_rx);
        decode_to_egress_rxs.push(from_dec_egress_rx);
    }

    // Drop template senders so EOF closes channels once every tile finishes.
    drop(app_out_tx);

    // App-in -> EncodeTile[0..M] channels and EncodeTile -> Egress rings.
    let mut app_to_encodes: Vec<(EncodeReqTx, SharedTileWaker)> = Vec::with_capacity(plan.encode_tiles);
    let mut encode_to_egress_rxs: Vec<LinkRx<FragDesc>> = Vec::with_capacity(plan.encode_tiles);
    let relay_compact_group = node_type == NodeType::Relay && plan.encode_tiles == 1 && !plan.pin_cores;
    let plumbing_group_id = if plan.single_cooperative_group {
        0u8
    } else if relay_compact_group {
        u8::try_from(plan.decode_tiles).unwrap_or(u8::MAX)
    } else {
        u8::try_from(plan.decode_tiles + plan.encode_tiles).unwrap_or(u8::MAX)
    };

    for m in 0..plan.encode_tiles {
        let enc_owner_id = SlabOwnerId(u16::try_from(2 + m).expect("encode slab owner id"));
        let (mut enc_slab, enc_access) = topo
            .add_slab(enc_owner_id, plan.encode_slab_slots)
            .expect("encode_slab must fit within TileMemoryProfile budget");
        let enc_egress_free = enc_slab
            .add_return_ring("egress_bridge", plan.encode_slab_slots)
            .expect("encode egress return ring");
        slabs_by_owner.push((enc_owner_id.0, enc_access));
        free_by_owner.push((enc_owner_id.0, enc_egress_free));

        let (to_egress_tx, from_enc_egress_rx) = topo
            .add_spsc_link::<FragDesc>(&format!("encode_{m}_to_egress"), plan.ring_depth, LinkPolicy::Reliable)
            .expect("encode_to_egress link");
        let (app_tx, from_app_rx) =
            crossfire::spsc::bounded_blocking::<ProdEncodeRequest>(ENCODE_INPUT_CHANNEL_CAPACITY);
        let enc_waker: SharedTileWaker = Arc::new(OnceLock::new());

        let tile = StageEncodeTile {
            name: format!("encode_{m}"),
            encoder: Arc::clone(&encoder),
            exit_ack_proc: (node_type != NodeType::Entry).then(|| Arc::clone(&exit_ack_proc)),
            peers: Arc::clone(&peers),
            counters: counters.clone(),
            slab: enc_slab,
            from_app: from_app_rx,
            app_waker: Arc::clone(&enc_waker),
            to_egress: to_egress_tx,
            egress_signal: egress_signal.clone(),
            active_encodes: Arc::clone(&active_encodes),
            stop: Arc::clone(&stop_flag),
            dispatch: dispatch.clone(),
            finished: false,
        };

        let placement = if plan.pin_cores {
            Placement::Dedicated {
                core: Some(plan.decode_tiles + m),
            }
        } else if plan.single_cooperative_group {
            Placement::CooperativeGroup(0)
        } else if relay_compact_group {
            Placement::CooperativeGroup(plumbing_group_id)
        } else {
            Placement::CooperativeGroup(u8::try_from(plan.decode_tiles + m).unwrap_or(u8::MAX))
        };
        topo.add_tile(tile, placement).expect("register encode tile");

        app_to_encodes.push((app_tx, enc_waker));
        encode_to_egress_rxs.push(from_enc_egress_rx);
    }

    // AckOutTile -> Egress ring.
    let (ack_to_egress_tx, ack_to_egress_rx) = topo
        .add_spsc_link::<FragDesc>("ack_out_to_egress", plan.ring_depth, LinkPolicy::Reliable)
        .expect("ack_out_to_egress link");

    let ack_out_tile = StageAckOutTile {
        packet_key,
        encoder: Arc::clone(&encoder),
        peers: Arc::clone(&peers),
        slab: ack_slab,
        batcher: PeerAckBatcher::new(cfg.ack_config.ack_buffer_interval, cfg.ack_config.ack_grouping_capacity),
        from_decodes: decode_to_ack_rxs,
        to_egress: ack_to_egress_tx,
        egress_signal: egress_signal.clone(),
        active_decodes: Arc::clone(&active_decodes),
        active_ack_outs: Arc::clone(&active_ack_outs),
        pending_batches: VecDeque::new(),
        eof_drained: false,
        finished: false,
        stop: Arc::clone(&stop_flag),
        dispatch: dispatch.clone(),
        origin: Instant::now(),
        batch: [FragDesc::default(); MAX_BATCH],
    };

    let plumbing_placement = if plan.pin_cores {
        Placement::Dedicated { core: None }
    } else {
        Placement::CooperativeGroup(plumbing_group_id)
    };
    topo.add_tile(ack_out_tile, plumbing_placement)
        .expect("register ack_out tile");

    // Role-specific incoming acknowledgement tile (`Relay` -> TicketTile, `Exit` -> ExitShareTile, `Entry` -> none).
    match node_type {
        NodeType::Relay => {
            let disconnected = vec![false; ack_in_rxs.len()];
            let ticket_tile = StageTicketTile {
                ticket_proc: Arc::clone(&ticket_proc),
                exit_ack_proc: Arc::clone(&exit_ack_proc),
                from_decodes: ack_in_rxs,
                disconnected,
                to_ticket_events: Some(ticket_events_tx),
                to_ssa_events: Some(ssa_events_tx),
                waker: Arc::clone(&ack_in_waker),
                stop: Arc::clone(&stop_flag),
                dispatch: dispatch.clone(),
                finished: false,
            };
            topo.add_tile(ticket_tile, plumbing_placement)
                .expect("register ticket tile");
        }
        NodeType::Exit => {
            drop(ticket_events_tx);
            let disconnected = vec![false; ack_in_rxs.len()];
            let exit_tile = StageExitShareTile {
                exit_ack_proc: Arc::clone(&exit_ack_proc),
                from_decodes: ack_in_rxs,
                disconnected,
                to_ssa_events: Some(ssa_events_tx),
                waker: Arc::clone(&ack_in_waker),
                stop: Arc::clone(&stop_flag),
                dispatch: dispatch.clone(),
                finished: false,
            };
            topo.add_tile(exit_tile, plumbing_placement)
                .expect("register exit share tile");
        }
        NodeType::Entry => {
            drop(ticket_events_tx);
            drop(ssa_events_tx);
        }
    }

    // Stage 3B fused egress (when active): wire `StageMixTile` -> `StagePerPeerEgressTile` inside
    // the tile topology instead of spawning an async `egress_out_bridge`.
    let bridge_egress_state = if let Some(fused) = fused_egress {
        let total_slab_slots = plan.net_slab_slots + plan.ack_slab_slots + plan.encode_tiles * plan.encode_slab_slots;
        let mix_eof = Arc::new(AtomicBool::new(false));
        let (mix_to_egress_tx, mix_to_egress_rx) = topo
            .add_spsc_link::<FragDesc>("mix_to_peer_egress", plan.ring_depth, LinkPolicy::Reliable)
            .expect("mix_to_peer_egress link");

        let mix_tile = StageMixTile::new(
            &fused.mixer_cfg,
            total_slab_slots,
            ack_to_egress_rx,
            encode_to_egress_rxs,
            decode_to_egress_rxs,
            mix_to_egress_tx,
            Arc::clone(&peers),
            counters.clone(),
            Arc::clone(&active_decodes),
            Arc::clone(&active_encodes),
            Arc::clone(&active_ack_outs),
            Arc::clone(&mix_eof),
            Arc::clone(&stop_flag),
            dispatch.clone(),
        );
        let peer_egress_tile = StagePerPeerEgressTile::new(
            mix_to_egress_rx,
            slabs_by_owner,
            free_by_owner,
            Arc::clone(&peers),
            fused.peer_egress,
            mix_eof,
            Arc::clone(&stop_flag),
            dispatch,
        );

        let egress_placement = if plan.pin_cores {
            Placement::Dedicated { core: None }
        } else if plan.single_cooperative_group {
            Placement::CooperativeGroup(0)
        } else if available_parallelism >= 8 {
            Placement::CooperativeGroup(plumbing_group_id.saturating_add(1))
        } else {
            plumbing_placement
        };

        topo.add_tile(mix_tile, egress_placement)
            .expect("register stage mix tile");
        topo.add_tile(peer_egress_tile, egress_placement)
            .expect("register stage per-peer egress tile");
        None
    } else {
        Some((
            ack_to_egress_rx,
            encode_to_egress_rxs,
            decode_to_egress_rxs,
            slabs_by_owner,
            free_by_owner,
            egress_signal
                .clone()
                .expect("egress_signal must exist when fused_egress is None"),
        ))
    };

    let topology = topo
        .build()
        .expect("tile packet pipeline topology must fit memory budget");
    let runner_handle = if plan.pin_cores {
        TileRunnerHandle::Threaded(
            ThreadedRunner::start(topology, ThreadedConfig::default()).expect("start threaded tile runner"),
        )
    } else {
        TileRunnerHandle::Cooperative(
            CooperativeRunner::start(topology, CooperativeConfig::default()).expect("start cooperative tile runner"),
        )
    };

    let supervisor_guard = Arc::new(TileSupervisorGuard {
        stop_flag: Arc::clone(&stop_flag),
        stop_handle: runner_handle.stop_handle(),
        egress_signal,
        runner: parking_lot::Mutex::new(Some(runner_handle)),
        stopped: AtomicBool::new(false),
    });

    let (wire_out, wire_in) = (wire_msg.0.with_timeout(QUEUE_SEND_TIMEOUT), wire_msg.1);
    let (app_out, app_in) = (api.0.with_timeout(QUEUE_SEND_TIMEOUT), api.1);
    let ticket_events = ticket_events.with_timeout(QUEUE_SEND_TIMEOUT);
    let ssa_events = ssa_events.with_timeout(QUEUE_SEND_TIMEOUT);

    let mut processes = AbortableList::default();

    // 1) MsgOut: app_in_bridge (also owns the TileSupervisorGuard so abort_all tears down tile threads).
    let app_bridge = hopr_utils::spawn_as_abortable!(
        run_app_in_bridge(app_in, app_to_encodes, Arc::clone(&stop_flag))
            .in_current_span()
            .with_current_subscriber()
    );
    processes.insert(
        PacketPipelineProcesses::MsgOut,
        TileSupervisedTask {
            inner: app_bridge,
            guard: Arc::clone(&supervisor_guard),
        },
    );

    // 2) MsgIn: wire_in_bridge.
    processes.insert(
        PacketPipelineProcesses::MsgIn,
        hopr_utils::spawn_as_abortable!(
            run_wire_in_bridge(
                wire_in,
                Arc::clone(&peers),
                net_rx_slab,
                wire_to_decodes,
                Arc::clone(&wire_in_eof),
                Arc::clone(&stop_flag),
            )
            .in_current_span()
            .with_current_subscriber()
        ),
    );

    // 3) AckOut: egress_out_bridge (non-fused Stage 3A mode only; Stage 3B runs Mix + PerPeerEgress on tiles).
    if let Some((
        ack_to_egress_rx,
        encode_to_egress_rxs,
        decode_to_egress_rxs,
        slabs_by_owner,
        free_by_owner,
        bridge_signal,
    )) = bridge_egress_state
    {
        processes.insert(
            PacketPipelineProcesses::AckOut,
            hopr_utils::spawn_as_abortable!(
                run_egress_out_bridge(
                    ack_to_egress_rx,
                    encode_to_egress_rxs,
                    decode_to_egress_rxs,
                    slabs_by_owner,
                    free_by_owner,
                    Arc::clone(&peers),
                    counters,
                    wire_out,
                    bridge_signal,
                    Arc::clone(&active_decodes),
                    Arc::clone(&active_encodes),
                    Arc::clone(&active_ack_outs),
                    Arc::clone(&stop_flag),
                )
                .in_current_span()
                .with_current_subscriber()
            ),
        );
    } else {
        drop(wire_out);
    }

    // 4) AckIn: events_out_bridge (pumps app_out, ticket_events, ssa_events concurrently).
    processes.insert(
        PacketPipelineProcesses::AckIn,
        hopr_utils::spawn_as_abortable!(
            run_events_out_bridge(
                app_out_rx,
                ticket_events_rx,
                ssa_events_rx,
                app_out,
                ticket_events,
                ssa_events,
            )
            .in_current_span()
            .with_current_subscriber()
        ),
    );

    processes
}

async fn run_wire_in_bridge<WIn>(
    wire_in: WIn,
    peers: Arc<PeerRegistry>,
    mut net_rx_slab: SlabOwner,
    mut to_decodes: Vec<LinkTx<FragDesc>>,
    wire_in_eof: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) where
    WIn: futures::Stream<Item = (PeerId, Bytes)> + Send + 'static,
{
    let origin = Instant::now();
    let decode_count = to_decodes.len();
    futures::pin_mut!(wire_in);

    while let Some((peer_id, data)) = wire_in.next().await {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if data.len() > SLOT_SIZE {
            tracing::trace!(%peer_id, len = data.len(), "dropping oversized wire packet");
            #[cfg(all(feature = "telemetry", not(test)))]
            crate::protocol::pipeline::METRIC_PACKET_REJECTED_COUNT.increment(&["undecodable"]);
            continue;
        }

        let peer_idx = peers.register_peer_id(peer_id);
        let shard = (peer_idx as usize) % decode_count;

        let slot_idx = loop {
            net_rx_slab.reclaim();
            if let Some(slot) = net_rx_slab.alloc() {
                break slot;
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            futures_timer::Delay::new(BACKPRESSURE_YIELD_INTERVAL).await;
        };

        if let Ok(mut slot) = net_rx_slab.try_slot_mut(slot_idx) {
            slot[..data.len()].copy_from_slice(&data);
        } else {
            net_rx_slab.free_local(slot_idx);
            continue;
        }

        let now_ns = u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut desc = FragDesc::with_slot(
            net_rx_slab.owner(),
            slot_idx,
            data.len() as u16,
            FragKind::RawWire,
            now_ns,
        );
        desc.peer_idx = peer_idx;

        loop {
            match to_decodes[shard].try_push(desc) {
                Ok(_) => break,
                Err(hopr_tile::PushError::Full(item)) => {
                    desc = item;
                    if stop.load(Ordering::Acquire) {
                        net_rx_slab.free_local(slot_idx);
                        return;
                    }
                    futures_timer::Delay::new(BACKPRESSURE_YIELD_INTERVAL).await;
                }
                Err(hopr_tile::PushError::Dropped) => {
                    net_rx_slab.free_local(slot_idx);
                    break;
                }
            }
        }
    }

    wire_in_eof.store(true, Ordering::Release);
    for tx in &to_decodes {
        tx.notify_consumers();
    }
    tracing::warn!(
        task = "transport (protocol - tile wire ingress)",
        "long-running background task finished"
    );
}

async fn run_app_in_bridge<AppIn>(app_in: AppIn, to_encodes: Vec<(EncodeReqTx, SharedTileWaker)>, stop: Arc<AtomicBool>)
where
    AppIn: futures::Stream + Send + 'static,
    AppIn::Item: Into<WithContext<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>> + Send,
{
    let encode_count = to_encodes.len();
    futures::pin_mut!(app_in);

    while let Some(item) = app_in.next().await {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let ((routing, data), span) = item.into().into_parts();
        let pseudonym = routing_pseudonym(&routing);
        let shard = pseudonym_shard(&pseudonym, encode_count);
        let mut req = ProdEncodeRequest { routing, data, span };

        loop {
            match to_encodes[shard].0.try_send(req) {
                Ok(()) => {
                    if let Some(w) = to_encodes[shard].1.get() {
                        w.wake_if_parked();
                    }
                    break;
                }
                Err(crossfire::TrySendError::Full(returned)) => {
                    req = returned;
                    if let Some(w) = to_encodes[shard].1.get() {
                        w.wake_if_parked();
                    }
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    futures_timer::Delay::new(BACKPRESSURE_YIELD_INTERVAL).await;
                }
                Err(crossfire::TrySendError::Disconnected(_)) => break,
            }
        }
    }

    // Drop senders before waking so EncodeTiles observe TryRecvError::Disconnected cleanly.
    let wakers: Vec<SharedTileWaker> = to_encodes.into_iter().map(|(_, w)| w).collect();
    for waker in wakers {
        if let Some(w) = waker.get() {
            w.wake_if_parked();
        }
    }
    tracing::warn!(
        task = "transport (protocol - tile app egress)",
        "long-running background task finished"
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_egress_out_bridge<WOut>(
    mut ack_rx: LinkRx<FragDesc>,
    mut encode_rxs: Vec<LinkRx<FragDesc>>,
    mut decode_rxs: Vec<LinkRx<FragDesc>>,
    slabs_by_owner: Vec<(u16, SlabAccess)>,
    mut free_by_owner: Vec<(u16, FreeTx)>,
    peers: Arc<PeerRegistry>,
    counters: PeerProtocolCounterRegistry,
    mut wire_out: WOut,
    egress_signal: Arc<AsyncSignal>,
    active_decodes: Arc<AtomicUsize>,
    active_encodes: Arc<AtomicUsize>,
    active_ack_outs: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) where
    WOut: futures::Sink<(PeerId, Bytes)> + Unpin + Send + 'static,
    WOut::Error: std::error::Error,
{
    let mut batch = [FragDesc::default(); MAX_BATCH];

    loop {
        let mut drained_any = false;

        // Strict priority order: 1) Ack batches, 2) Originated packets, 3) Relayed packets.
        let n_ack = ack_rx.drain_batch(&mut batch);
        if n_ack > 0 {
            drained_any = true;
            dispatch_egress_batch(
                &batch[..n_ack],
                &slabs_by_owner,
                &mut free_by_owner,
                &peers,
                &counters,
                &mut wire_out,
            )
            .await;
        }

        for rx in &mut encode_rxs {
            let n = rx.drain_batch(&mut batch);
            if n > 0 {
                drained_any = true;
                dispatch_egress_batch(
                    &batch[..n],
                    &slabs_by_owner,
                    &mut free_by_owner,
                    &peers,
                    &counters,
                    &mut wire_out,
                )
                .await;
            }
        }

        for rx in &mut decode_rxs {
            let n = rx.drain_batch(&mut batch);
            if n > 0 {
                drained_any = true;
                dispatch_egress_batch(
                    &batch[..n],
                    &slabs_by_owner,
                    &mut free_by_owner,
                    &peers,
                    &counters,
                    &mut wire_out,
                )
                .await;
            }
        }

        if drained_any {
            continue;
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        let all_done = active_decodes.load(Ordering::Acquire) == 0
            && active_encodes.load(Ordering::Acquire) == 0
            && active_ack_outs.load(Ordering::Acquire) == 0;
        if all_done {
            let still_pending = ack_rx.pending() > 0
                || encode_rxs.iter().any(|rx| rx.pending() > 0)
                || decode_rxs.iter().any(|rx| rx.pending() > 0);
            if !still_pending {
                break;
            }
            continue;
        }

        egress_signal.wait().await;
    }

    let _ = wire_out.close().await;
    tracing::warn!(
        task = "transport (protocol - tile wire egress)",
        "long-running background task finished"
    );
}

async fn dispatch_egress_batch<WOut>(
    descs: &[FragDesc],
    slabs_by_owner: &[(u16, SlabAccess)],
    free_by_owner: &mut [(u16, FreeTx)],
    peers: &PeerRegistry,
    counters: &PeerProtocolCounterRegistry,
    wire_out: &mut WOut,
) where
    WOut: futures::Sink<(PeerId, Bytes)> + Unpin,
    WOut::Error: std::error::Error,
{
    for &desc in descs {
        let payload = slabs_by_owner
            .iter()
            .find(|(owner, _)| *owner == desc.slab_owner)
            .and_then(|(_, slab)| {
                let slot = slab.try_slot_ref(desc.slot_idx).ok()?;
                let len = usize::from(desc.len).min(SLOT_SIZE);
                Some(Bytes::copy_from_slice(&slot[..len]))
            });

        // Return the slab slot immediately so a slow wire_out timeout never pins slab memory.
        if let Some((_, free_tx)) = free_by_owner.iter_mut().find(|(owner, _)| *owner == desc.slab_owner) {
            let _ = free_tx.try_free(desc.slot_idx);
        }

        let Some(bytes) = payload else {
            continue;
        };
        let Some((_, peer_id)) = peers.get_key_and_peer(desc.peer_idx) else {
            continue;
        };

        match wire_out.send((peer_id, bytes)).await {
            Ok(()) => record_egress_accepted(peers, counters, desc),
            Err(error) => {
                tracing::error!(%error, "failed to forward packet from tile egress bridge to transport layer");
            }
        }
    }
}

async fn run_events_out_bridge<AppOut, TEvt, SEvt>(
    app_out_rx: crossfire::AsyncRx<crossfire::mpsc::Array<AppOutMsg>>,
    ticket_events_rx: crossfire::AsyncRx<crossfire::mpsc::Array<TicketEvent>>,
    ssa_events_rx: crossfire::AsyncRx<crossfire::mpsc::Array<HoprShareResolution>>,
    app_out: AppOut,
    mut ticket_events: TEvt,
    mut ssa_events: SEvt,
) where
    AppOut: futures::Sink<(HoprPseudonym, ApplicationDataIn)> + Send + 'static,
    AppOut::Error: std::error::Error,
    TEvt: futures::Sink<TicketEvent> + Unpin + Send + 'static,
    TEvt::Error: std::error::Error,
    SEvt: futures::Sink<HoprShareResolution> + Unpin + Send + 'static,
    SEvt::Error: std::error::Error,
{
    let app_pump = async move {
        futures::pin_mut!(app_out);
        let mut sink = ContextSink::new(app_out);
        while let Ok(msg) = app_out_rx.recv().await {
            if let Err(error) = sink.send(msg).await {
                tracing::error!(%error, "failed to deliver decoded final packet to application sink");
            }
        }
        let _ = sink.close().await;
    };

    let ticket_pump = async move {
        while let Ok(evt) = ticket_events_rx.recv().await {
            if let Err(error) = ticket_events.send(evt).await {
                tracing::error!(%error, "failed to deliver ticket event from tile pipeline");
            }
        }
        let _ = ticket_events.close().await;
    };

    let ssa_pump = async move {
        while let Ok(res) = ssa_events_rx.recv().await {
            if let Err(error) = ssa_events.send(res).await {
                tracing::error!(%error, "failed to deliver pix share resolution from tile pipeline");
            }
        }
        let _ = ssa_events.close().await;
    };

    futures::future::join3(app_pump, ticket_pump, ssa_pump).await;
    tracing::warn!(
        task = "transport (protocol - tile events)",
        "long-running background task finished"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use anyhow::Context as _;
    use futures::channel::mpsc;
    use hopr_api::types::{
        crypto::prelude::{ChainKeypair, Hash},
        crypto_random::Randomizable,
        internal::{
            path::ValidatedPath,
            prelude::{Ticket, TicketBuilder, WinningProbability},
        },
        primitive::prelude::{Address, BytesRepresentable},
    };
    use hopr_crypto_packet::{
        HoprSsaCommitmentState,
        errors::{TicketValidationError, ValidationErrorKind},
        prelude::PacketSignals,
    };
    use hopr_protocol_pix::{
        CoefficientIndex, EncryptedPartialSsaShare, PixGroup, PixGroupRepr, PixParams, PolynomialIndex,
        SsaCommitmentProof, SsaCommitmentState, SsaId, TaggedEncryptedPartialSsaShare,
    };

    use super::*;
    use crate::protocol::pipeline::{AcknowledgementPipelineConfig, PipelineEngine};

    fn tile_config(decode_tiles: Option<usize>, encode_tiles: Option<usize>, pin_cores: bool) -> PacketPipelineConfig {
        PacketPipelineConfig {
            ack_config: AcknowledgementPipelineConfig {
                ack_buffer_interval: Duration::from_millis(20),
                ..Default::default()
            },
            engine: PipelineEngine::Tile(TilePipelineConfig {
                decode_tiles,
                encode_tiles,
                memory_profile: TileMemoryProfile::Edge,
                pin_cores,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn signed_test_ticket(index: u64) -> anyhow::Result<(Ticket, Address)> {
        let issuer = ChainKeypair::random();
        let issuer_addr = issuer.public().to_address();
        let ticket = *TicketBuilder::default()
            .amount(10)
            .counterparty(Address::new(&[10u8; Address::SIZE]))
            .eth_challenge(Default::default())
            .win_prob(WinningProbability::ALWAYS)
            .channel_epoch(1)
            .index(index)
            .build_signed(&issuer, &Hash::default())?
            .verified_ticket();
        Ok((ticket, issuer_addr))
    }

    struct ScriptedEncoder {
        next_hop: OffchainPublicKey,
        encoded_acks: Arc<AtomicUsize>,
        emit_encrypted_share: bool,
    }

    impl PacketEncoder for ScriptedEncoder {
        type Error = std::io::Error;

        fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
            &self,
            data: T,
            _: ResolvedTransportRouting<HoprSurb>,
            _: S,
            _: Option<u8>,
        ) -> Result<OutgoingPacket, Self::Error> {
            let encrypted_pix_share = if self.emit_encrypted_share {
                let raw = vec![1u8; std::mem::size_of::<EncryptedPartialSsaShare<HoprPixSpec>>()];
                let partial_share = EncryptedPartialSsaShare::<HoprPixSpec>::try_from(raw.as_slice())
                    .expect("valid encrypted share bytes");
                Some(TaggedEncryptedPartialSsaShare {
                    pseudonym: HoprPseudonym::random(),
                    nonce: Default::default(),
                    partial_share,
                })
            } else {
                None
            };
            Ok(OutgoingPacket {
                next_hop: self.next_hop,
                ack_challenge: HalfKeyChallenge::default(),
                data: Bytes::copy_from_slice(data.as_ref()),
                encrypted_pix_share,
                minted_surbs: Vec::new(),
                forward_receipt_tag: None,
            })
        }

        fn encode_acknowledgements(
            &self,
            acks: &[VerifiedAcknowledgement],
            destination: &OffchainPublicKey,
        ) -> Result<OutgoingPacket, Self::Error> {
            self.encoded_acks.fetch_add(acks.len(), Ordering::SeqCst);
            Ok(OutgoingPacket {
                next_hop: *destination,
                ack_challenge: HalfKeyChallenge::default(),
                // Prefix 0xAA + ack count so tests can distinguish encoded ack batches from data packets.
                data: Bytes::from(vec![0xAA, acks.len() as u8]),
                encrypted_pix_share: None,
                minted_surbs: Vec::new(),
                forward_receipt_tag: None,
            })
        }
    }

    struct ScriptedDecoder {
        peer: OffchainPublicKey,
        next_hop: OffchainPublicKey,
        session: HoprPseudonym,
        ticket: Ticket,
        issuer: Address,
    }

    impl PacketDecoder for ScriptedDecoder {
        type Error = std::io::Error;

        fn decode(&self, _: PeerId, data: Bytes) -> Result<IncomingPacket, IncomingPacketError<Self::Error>> {
            match data.first().copied().unwrap_or(255) {
                0 => {
                    let app = ApplicationData::new(42u64, vec![7, 8, 9]).expect("valid app data");
                    Ok(IncomingPacket::Final(Box::new(IncomingFinalPacket {
                        packet_tag: Default::default(),
                        previous_hop: self.peer,
                        sender: self.session,
                        replied_on_surb: None,
                        plain_text: app.to_bytes().into(),
                        ack_key: HalfKey::default(),
                        info: AuxiliaryPacketInfo {
                            packet_signals: PacketSignals::full(),
                            num_surbs: 3,
                            num_evicted_surbs: 1,
                            min_return_path_hops: Some(2),
                            forward_receipt_tag: Some(42),
                        },
                    })))
                }
                1 => Ok(IncomingPacket::Acknowledgement(Box::new(
                    IncomingAcknowledgementPacket {
                        packet_tag: Default::default(),
                        previous_hop: self.peer,
                        received_acks: vec![
                            VerifiedAcknowledgement::random(&OffchainKeypair::random()).leak(),
                            VerifiedAcknowledgement::random(&OffchainKeypair::random()).leak(),
                        ],
                    },
                ))),
                2 => Err(IncomingPacketError::Undecodable(std::io::Error::other("bad wire"))),
                3 => Err(IncomingPacketError::Replay(Box::new(self.peer))),
                4 => Err(IncomingPacketError::ProcessingError(
                    Box::new(self.peer),
                    std::io::Error::other("processing failed"),
                )),
                5 => Err(IncomingPacketError::DuplicateTicketIndex(
                    Box::new(self.peer),
                    Box::new(self.ticket),
                    self.issuer,
                )),
                6 => Err(IncomingPacketError::InvalidTicket(
                    Box::new(self.peer),
                    TicketValidationError {
                        ticket: Box::new(self.ticket),
                        issuer: Some(self.issuer),
                        kind: ValidationErrorKind::InvalidSigner,
                    },
                )),
                7 => {
                    let issuer = ChainKeypair::random();
                    let verified = TicketBuilder::default()
                        .amount(10)
                        .counterparty(Address::new(&[10u8; Address::SIZE]))
                        .eth_challenge(Default::default())
                        .win_prob(WinningProbability::ALWAYS)
                        .channel_epoch(1)
                        .index(99)
                        .build_signed(&issuer, &Hash::default())
                        .expect("signed ticket");
                    let unacked = verified.into_unacknowledged(HalfKey::default());
                    Ok(IncomingPacket::Forwarded(Box::new(IncomingForwardedPacket {
                        packet_tag: Default::default(),
                        previous_hop: self.peer,
                        next_hop: self.next_hop,
                        data: Bytes::from_static(&[0xBB, 0xCC]),
                        ack_key_prev_hop: HalfKey::default(),
                        ack_challenge: HalfKeyChallenge::default(),
                        received_ticket: unacked,
                    })))
                }
                _ => Err(IncomingPacketError::Undecodable(std::io::Error::other("unknown"))),
            }
        }
    }

    #[derive(Clone)]
    struct CountingTicketProc {
        insert_should_fail: bool,
        ack_calls: Arc<AtomicUsize>,
    }

    impl UnacknowledgedTicketProcessor for CountingTicketProc {
        type Error = std::io::Error;

        fn is_duplicate_ticket_index_error(_: &Self::Error) -> bool {
            true
        }

        fn insert_unacknowledged_ticket(
            &self,
            _: &OffchainPublicKey,
            _: HalfKeyChallenge,
            _: UnacknowledgedTicket,
        ) -> Result<(), Self::Error> {
            if self.insert_should_fail {
                Err(std::io::Error::other("duplicate index"))
            } else {
                Ok(())
            }
        }

        fn acknowledge_tickets(
            &self,
            _: OffchainPublicKey,
            _: Vec<Acknowledgement>,
        ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>> {
            self.ack_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[derive(Clone)]
    struct CountingExitProc {
        ssa_id: SsaId<HoprPseudonym>,
        insert_calls: Arc<AtomicUsize>,
        ack_calls: Arc<AtomicUsize>,
    }

    impl ExitAcknowledgementShareProcessor<HoprPixSpec> for CountingExitProc {
        type Error = std::io::Error;

        fn has_pending_shares(&self, _: &OffchainPublicKey) -> bool {
            true
        }

        fn new_exit_commitment(
            &self,
            _: SsaId<HoprPseudonym>,
            _: PixParams,
        ) -> Result<PixGroup<HoprPixSpec>, Self::Error> {
            Ok(PixGroup::<HoprPixSpec>::default())
        }

        fn insert_coefficient_commitments(
            &self,
            ssa_id: SsaId<SimplePseudonym>,
            _: CoefficientIndex,
            _: Option<SsaCommitmentProof<HoprPixSpec>>,
            _: impl Iterator<Item = (PolynomialIndex, PixGroupRepr<HoprPixSpec>)>,
        ) -> Result<HoprSsaCommitmentState, Self::Error> {
            Ok(SsaCommitmentState::new(ssa_id))
        }

        fn retire_ssa(&self, _: SsaId<HoprPseudonym>) {}

        fn insert_encrypted_share(
            &self,
            _: &OffchainPublicKey,
            _: HalfKeyChallenge,
            _: TaggedEncryptedPartialSsaShare<HoprPixSpec>,
        ) -> Result<(), Self::Error> {
            self.insert_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn acknowledge_shares(
            &self,
            _: OffchainPublicKey,
            _: Vec<Acknowledgement>,
        ) -> Result<Vec<HoprShareResolution>, Self::Error> {
            self.ack_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![HoprShareResolution::AlmostRecoveredSsa(self.ssa_id)])
        }
    }

    #[derive(Clone)]
    struct NeverReadySink;

    impl futures::Sink<(PeerId, Bytes)> for NeverReadySink {
        type Error = std::convert::Infallible;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _: (PeerId, Bytes)) -> Result<(), Self::Error> {
            unreachable!("sink never becomes ready")
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn topology_plan_adapts_to_role_profile_and_cores() {
        let edge_plan = resolve_topology_plan(
            NodeType::Entry,
            TilePipelineConfig {
                memory_profile: TileMemoryProfile::Edge,
                ..Default::default()
            },
            4,
        );
        assert_eq!(edge_plan.decode_tiles, 1);
        assert_eq!(edge_plan.encode_tiles, 1);
        assert!(edge_plan.single_cooperative_group);

        let relay_4 = resolve_topology_plan(NodeType::Relay, TilePipelineConfig::default(), 4);
        assert_eq!(relay_4.decode_tiles, 3);
        assert_eq!(relay_4.encode_tiles, 1);
        assert!(!relay_4.single_cooperative_group);

        let exit_4 = resolve_topology_plan(NodeType::Exit, TilePipelineConfig::default(), 4);
        assert_eq!(exit_4.decode_tiles, 1);
        assert_eq!(exit_4.encode_tiles, 2);

        let relay_8 = resolve_topology_plan(NodeType::Relay, TilePipelineConfig::default(), 8);
        assert_eq!(relay_8.decode_tiles, 4);
        assert_eq!(relay_8.encode_tiles, 2);
    }

    #[rstest::rstest]
    #[case::relay(NodeType::Relay)]
    #[case::exit(NodeType::Exit)]
    #[case::entry(NodeType::Entry)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tile_engine_enforces_role_parity_and_drains_finite_streams(#[case] role: NodeType) -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let peer = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let session = HoprPseudonym::random();
        let ssa_id = SsaId::new(session, 1.try_into()?);
        let (ticket, issuer) = signed_test_ticket(7)?;

        let (wire_tx, wire_rx) = mpsc::channel(16);
        let (app_tx, app_rx) = mpsc::channel(16);
        let (ssa_tx, ssa_rx) = mpsc::channel(16);
        let (ticket_tx, _ticket_rx) = mpsc::channel(16);

        let encoded_acks = Arc::new(AtomicUsize::new(0));
        let ticket_ack_calls = Arc::new(AtomicUsize::new(0));
        let exit_insert_calls = Arc::new(AtomicUsize::new(0));
        let exit_ack_calls = Arc::new(AtomicUsize::new(0));
        let counters = PeerProtocolCounterRegistry::default();

        let outgoing = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![9, 10])?);
        let expected_outgoing = outgoing.data.to_bytes();
        let path = ValidatedPath::direct(peer, ChainKeypair::random().public().to_address());

        let processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            role,
            key,
            (
                wire_tx,
                futures::stream::iter([0u8, 1].map(|marker| (PeerId::from(peer), Bytes::from(vec![marker])))),
            ),
            (
                ScriptedEncoder {
                    next_hop: peer,
                    encoded_acks: Arc::clone(&encoded_acks),
                    emit_encrypted_share: true,
                },
                ScriptedDecoder {
                    peer,
                    next_hop,
                    session,
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: false,
                ack_calls: Arc::clone(&ticket_ack_calls),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::clone(&exit_insert_calls),
                ack_calls: Arc::clone(&exit_ack_calls),
            },
            ticket_tx,
            ssa_tx,
            tile_config(Some(1), Some(1), false),
            (
                app_tx,
                futures::stream::iter([(ResolvedTransportRouting::forward_only(path), outgoing)]),
            ),
            counters.clone(),
            None,
        );

        for worker in [
            PacketPipelineProcesses::MsgIn,
            PacketPipelineProcesses::MsgOut,
            PacketPipelineProcesses::AckIn,
            PacketPipelineProcesses::AckOut,
        ] {
            assert!(processes.contains(&worker), "missing worker {worker:?} for {role:?}");
        }

        let (app, wire, resolutions) = tokio::time::timeout(Duration::from_secs(5), async {
            futures::join!(
                app_rx.collect::<Vec<_>>(),
                wire_rx.collect::<Vec<_>>(),
                ssa_rx.collect::<Vec<_>>()
            )
        })
        .await
        .context("tile pipeline must drain finite streams and close all outputs")?;

        assert_eq!(app.len(), 1);
        assert_eq!(app[0].0, session);
        assert_eq!(app[0].1.data.plain_text.as_ref(), [7, 8, 9]);
        assert_eq!(app[0].1.packet_info.signals_from_sender, PacketSignals::full());
        assert_eq!(app[0].1.packet_info.num_saved_surbs, 3);
        assert_eq!(app[0].1.packet_info.num_evicted_surbs, 1);
        assert_eq!(app[0].1.packet_info.min_return_path_hops, Some(2));
        assert_eq!(app[0].1.packet_info.forward_receipt_tag, Some(42));

        assert!(
            wire.iter()
                .any(|(target, bytes)| *target == PeerId::from(peer) && bytes.as_ref() == expected_outgoing.as_ref()),
            "encoded outgoing packet missing from wire_out"
        );
        assert_eq!(encoded_acks.load(Ordering::SeqCst), 1, "Final packet must emit one ack");

        assert_eq!(
            ticket_ack_calls.load(Ordering::SeqCst),
            usize::from(role == NodeType::Relay)
        );
        assert_eq!(
            exit_ack_calls.load(Ordering::SeqCst),
            usize::from(role != NodeType::Entry)
        );
        assert_eq!(
            exit_insert_calls.load(Ordering::SeqCst),
            usize::from(role != NodeType::Entry)
        );
        assert_eq!(resolutions.len(), usize::from(role != NodeType::Entry));
        if role != NodeType::Entry {
            assert_eq!(resolutions[0], HoprShareResolution::AlmostRecoveredSsa(ssa_id));
        }

        // Every role records received acks and accepted outgoing messages on counters.
        let peer_counters = counters.get_or_create(&peer);
        assert_eq!(peer_counters.totals(), (1, 2));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tile_engine_handles_all_five_decode_errors_and_unack_ticket_rejection() -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let peer = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let session = HoprPseudonym::random();
        let ssa_id = SsaId::new(session, 1.try_into()?);
        let (ticket, issuer) = signed_test_ticket(7)?;

        let (wire_tx, wire_rx) = mpsc::channel(32);
        let (app_tx, app_rx) = mpsc::channel(16);
        let (ticket_tx, ticket_rx) = mpsc::channel(16);
        let (ssa_tx, _ssa_rx) = mpsc::channel(16);

        let encoded_acks = Arc::new(AtomicUsize::new(0));

        // Markers:
        // 2 = Undecodable (no ack, no ticket event)
        // 3 = Replay (no ack, no ticket event)
        // 4 = ProcessingError (random ack, no ticket event)
        // 5 = DuplicateTicketIndex (random ack + RejectedTicket(index 7))
        // 6 = InvalidTicket (random ack + RejectedTicket(index 7))
        // 7 = Forwarded where insert_unacknowledged_ticket fails (random ack + RejectedTicket(index 99), NOT forwarded)
        let markers = [2u8, 3, 4, 5, 6, 7];

        let _processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            NodeType::Relay,
            key,
            (
                wire_tx,
                futures::stream::iter(markers.map(|m| (PeerId::from(peer), Bytes::from(vec![m])))),
            ),
            (
                ScriptedEncoder {
                    next_hop,
                    encoded_acks: Arc::clone(&encoded_acks),
                    emit_encrypted_share: false,
                },
                ScriptedDecoder {
                    peer,
                    next_hop,
                    session,
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: true,
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::new(AtomicUsize::new(0)),
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            ticket_tx,
            ssa_tx,
            tile_config(Some(1), Some(1), false),
            (
                app_tx,
                futures::stream::empty::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>(),
            ),
            PeerProtocolCounterRegistry::default(),
            None,
        );

        let (app, wire, events) = tokio::time::timeout(Duration::from_secs(5), async {
            futures::join!(
                app_rx.collect::<Vec<_>>(),
                wire_rx.collect::<Vec<_>>(),
                ticket_rx.collect::<Vec<_>>()
            )
        })
        .await
        .context("error parity run must finish cleanly")?;

        assert!(app.is_empty(), "error packets must not reach app_out");
        assert!(
            wire.iter().all(|(_, bytes)| bytes.first() == Some(&0xAA)),
            "failed Forwarded packet must not be forwarded; only ack batches allowed: {wire:?}"
        );
        // 4 random acks: ProcessingError + DuplicateTicketIndex + InvalidTicket + failed insert_unacknowledged_ticket.
        // Undecodable and Replay produce 0 acks.
        assert_eq!(encoded_acks.load(Ordering::SeqCst), 4);
        assert_eq!(events.len(), 3, "expected 3 RejectedTicket events: {events:?}");
        assert!(
            events
                .iter()
                .all(|e| matches!(e, TicketEvent::RejectedTicket(_, Some(_))))
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tile_engine_counts_message_taken_only_when_wire_sink_accepts() -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let next_hop = *OffchainKeypair::random().public();
        let (ticket, issuer) = signed_test_ticket(1)?;
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);

        let input: Vec<_> = (0..2u8)
            .map(|marker| {
                let data = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![marker])?);
                let path = ValidatedPath::direct(next_hop, ChainKeypair::random().public().to_address());
                anyhow::Ok((ResolvedTransportRouting::forward_only(path), data))
            })
            .collect::<Result<_, _>>()?;

        let counters = PeerProtocolCounterRegistry::default();
        let (app_tx, _app_rx) = mpsc::channel(4);

        let _processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            NodeType::Entry,
            key,
            (NeverReadySink, futures::stream::empty()),
            (
                ScriptedEncoder {
                    next_hop,
                    encoded_acks: Arc::new(AtomicUsize::new(0)),
                    emit_encrypted_share: false,
                },
                ScriptedDecoder {
                    peer: next_hop,
                    next_hop,
                    session: HoprPseudonym::random(),
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: false,
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::new(AtomicUsize::new(0)),
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            futures::sink::drain(),
            futures::sink::drain(),
            tile_config(Some(1), Some(1), false),
            (app_tx, futures::stream::iter(input)),
            counters.clone(),
            None,
        );

        // Wait past 2 * QUEUE_SEND_TIMEOUT (100 ms) so both packets encode and time out at wire_out.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let peer_counters = counters.get_or_create(&next_hop);
        assert_eq!(peer_counters.totals().0, 0, "timed-out packets must not count as taken");
        assert_eq!(peer_counters.take_sent(), 2, "both packets must still count as encoded");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tile_engine_preserves_per_pseudonym_order_across_parallel_encode_tiles() -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let next_hop = *OffchainKeypair::random().public();
        let (ticket, issuer) = signed_test_ticket(1)?;
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);

        let pseudonyms: Vec<HoprPseudonym> = (0..4).map(|_| HoprPseudonym::random()).collect();
        let mut input = Vec::new();
        for seq in 0u8..25 {
            for (p_idx, &pseudonym) in pseudonyms.iter().enumerate() {
                let data =
                    ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![p_idx as u8, seq])?);
                let path = ValidatedPath::direct(next_hop, ChainKeypair::random().public().to_address());
                let routing = ResolvedTransportRouting::Forward {
                    pseudonym,
                    forward_path: path,
                    return_paths: Vec::new(),
                };
                input.push((routing, data));
            }
        }

        let (wire_tx, wire_rx) = mpsc::channel(256);
        let (app_tx, _app_rx) = mpsc::channel(4);

        let _processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            NodeType::Entry,
            key,
            (wire_tx, futures::stream::empty()),
            (
                ScriptedEncoder {
                    next_hop,
                    encoded_acks: Arc::new(AtomicUsize::new(0)),
                    emit_encrypted_share: false,
                },
                ScriptedDecoder {
                    peer: next_hop,
                    next_hop,
                    session: HoprPseudonym::random(),
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: false,
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::new(AtomicUsize::new(0)),
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            futures::sink::drain(),
            futures::sink::drain(),
            tile_config(Some(1), Some(3), false),
            (app_tx, futures::stream::iter(input)),
            PeerProtocolCounterRegistry::default(),
            None,
        );

        let wire = tokio::time::timeout(Duration::from_secs(5), wire_rx.collect::<Vec<_>>())
            .await
            .context("parallel encode tiles must drain finite stream")?;

        assert_eq!(wire.len(), 100);
        let mut last_seq = [None::<u8>; 4];
        for (_, bytes) in wire {
            let app = ApplicationData::try_from(bytes.as_ref())?;
            let p_idx = usize::from(app.plain_text[0]);
            let seq = app.plain_text[1];
            let expected = last_seq[p_idx].map_or(0, |prev| prev + 1);
            assert_eq!(seq, expected, "out-of-order frame for pseudonym {p_idx}");
            last_seq[p_idx] = Some(seq);
        }
        assert!(last_seq.iter().all(|s| *s == Some(24)));
        Ok(())
    }

    #[rstest::rstest]
    #[case::cooperative(false)]
    #[case::threaded_pinned(true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_all_stops_and_joins_all_tile_threads_cleanly(#[case] pin_cores: bool) -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let peer = *OffchainKeypair::random().public();
        let (ticket, issuer) = signed_test_ticket(1)?;
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);

        for _ in 0..3 {
            let processes = crate::protocol::pipeline::run_packet_pipeline_inner(
                NodeType::Relay,
                key.clone(),
                (futures::sink::drain(), futures::stream::pending()),
                (
                    ScriptedEncoder {
                        next_hop: peer,
                        encoded_acks: Arc::new(AtomicUsize::new(0)),
                        emit_encrypted_share: false,
                    },
                    ScriptedDecoder {
                        peer,
                        next_hop: peer,
                        session: HoprPseudonym::random(),
                        ticket,
                        issuer,
                    },
                ),
                CountingTicketProc {
                    insert_should_fail: false,
                    ack_calls: Arc::new(AtomicUsize::new(0)),
                },
                CountingExitProc {
                    ssa_id,
                    insert_calls: Arc::new(AtomicUsize::new(0)),
                    ack_calls: Arc::new(AtomicUsize::new(0)),
                },
                futures::sink::drain(),
                futures::sink::drain(),
                tile_config(Some(1), Some(1), pin_cores),
                (
                    futures::sink::drain(),
                    futures::stream::pending::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>(),
                ),
                PeerProtocolCounterRegistry::default(),
                None,
            );

            // abort_all() must wake every parked tile and join its OS thread without blocking.
            let start = Instant::now();
            processes.abort_all();
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "abort_all took too long: {:?}",
                start.elapsed()
            );
            drop(processes);
        }
        Ok(())
    }

    #[derive(Clone)]
    struct MultiPeerRouterEncoder {
        /// Maps the first byte of the application payload (`0..N`) to the destination `OffchainPublicKey`.
        destinations: Arc<Vec<OffchainPublicKey>>,
    }

    impl PacketEncoder for MultiPeerRouterEncoder {
        type Error = std::io::Error;

        fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
            &self,
            data: T,
            _routing: ResolvedTransportRouting<HoprSurb>,
            _signals: S,
            _generation: Option<u8>,
        ) -> Result<OutgoingPacket, Self::Error> {
            let bytes = data.as_ref();
            let peer_idx = usize::from(*bytes.last().unwrap_or(&0)) % self.destinations.len();
            let mut framed = vec![0u8; crate::protocol::HOPR_PACKET_SIZE];
            let copy_len = bytes.len().min(framed.len());
            framed[..copy_len].copy_from_slice(&bytes[..copy_len]);
            Ok(OutgoingPacket {
                next_hop: self.destinations[peer_idx],
                ack_challenge: HalfKeyChallenge::default(),
                data: Bytes::from(framed),
                encrypted_pix_share: None,
                forward_receipt_tag: None,
                minted_surbs: Vec::new(),
            })
        }

        fn encode_acknowledgements(
            &self,
            _acks: &[VerifiedAcknowledgement],
            destination: &OffchainPublicKey,
        ) -> Result<OutgoingPacket, Self::Error> {
            Ok(OutgoingPacket {
                next_hop: *destination,
                ack_challenge: HalfKeyChallenge::default(),
                data: Bytes::from(vec![0u8; crate::protocol::HOPR_PACKET_SIZE]),
                encrypted_pix_share: None,
                forward_receipt_tag: None,
                minted_surbs: Vec::new(),
            })
        }
    }

    /// Per-peer mock `NetworkStreamControl` where `stalled_peer` never drains writes while every
    /// healthy peer drains frames into a recording vector and supports injecting inbound streams.
    struct MockPeerIo {
        read: async_channel_io::ChannelReader,
        write: async_channel_io::ChannelWriter,
        stalled: bool,
    }

    impl futures::AsyncRead for MockPeerIo {
        fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
            if self.stalled {
                return Poll::Pending;
            }
            Pin::new(&mut self.get_mut().read).poll_read(cx, buf)
        }
    }

    impl futures::AsyncWrite for MockPeerIo {
        fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            if self.stalled {
                return Poll::Pending;
            }
            Pin::new(&mut self.get_mut().write).poll_write(cx, buf)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.stalled {
                return Poll::Pending;
            }
            Pin::new(&mut self.get_mut().write).poll_flush(cx)
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.stalled {
                return Poll::Ready(Ok(()));
            }
            Pin::new(&mut self.get_mut().write).poll_close(cx)
        }
    }

    type MockIncomingStreamRx = futures::channel::mpsc::UnboundedReceiver<(PeerId, MockPeerIo)>;

    #[derive(Clone, Debug)]
    struct Stage3bMockControl {
        stalled_peer: Option<PeerId>,
        stalled_now: Arc<AtomicBool>,
        delivered: Arc<parking_lot::Mutex<std::collections::HashMap<PeerId, Vec<Vec<u8>>>>>,
        open_counts: Arc<parking_lot::Mutex<std::collections::HashMap<PeerId, usize>>>,
        incoming: Arc<parking_lot::Mutex<Option<MockIncomingStreamRx>>>,
    }

    #[async_trait::async_trait]
    impl hopr_api::network::traits::NetworkStreamControl for Stage3bMockControl {
        fn accept(
            self,
        ) -> Result<
            impl futures::Stream<Item = (PeerId, impl futures::AsyncRead + futures::AsyncWrite + Send)> + Send,
            impl std::error::Error,
        > {
            let rx = self.incoming.lock().take().expect("accept must be called once");
            Ok::<_, std::io::Error>(rx)
        }

        async fn open(
            self,
            peer: PeerId,
        ) -> Result<impl futures::AsyncRead + futures::AsyncWrite + Send, impl std::error::Error> {
            *self.open_counts.lock().entry(peer).or_insert(0) += 1;
            let is_stalled = self.stalled_peer == Some(peer) && self.stalled_now.load(Ordering::Acquire);
            let (_remote_tx, local_rx) = async_channel_io::pipe();
            let (local_tx, mut remote_rx) = async_channel_io::pipe();
            if !is_stalled {
                let delivered = Arc::clone(&self.delivered);
                tokio::spawn(async move {
                    use futures::AsyncReadExt as _;
                    let mut buf = vec![0u8; crate::protocol::HOPR_PACKET_SIZE];
                    while remote_rx.read_exact(&mut buf).await.is_ok() {
                        delivered.lock().entry(peer).or_default().push(buf.clone());
                    }
                });
            }
            Ok::<_, std::io::Error>(MockPeerIo {
                read: local_rx,
                write: local_tx,
                stalled: is_stalled,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stage_3b_fused_mix_and_per_peer_egress_isolates_stalled_peer_with_zero_healthy_drops() -> anyhow::Result<()>
    {
        let key = OffchainKeypair::random();
        let peer_keys: Vec<OffchainPublicKey> = (0..4).map(|_| *OffchainKeypair::random().public()).collect();
        let peer_ids: Vec<PeerId> = peer_keys.iter().copied().map(PeerId::from).collect();
        let stalled_peer_idx = 3usize;
        let stalled_peer_id = peer_ids[stalled_peer_idx];

        let (_in_tx, in_rx) = futures::channel::mpsc::unbounded();
        let delivered = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let open_counts = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let control = Stage3bMockControl {
            stalled_peer: Some(stalled_peer_id),
            stalled_now: Arc::new(AtomicBool::new(true)),
            delivered: Arc::clone(&delivered),
            open_counts: Arc::clone(&open_counts),
            incoming: Arc::new(parking_lot::Mutex::new(Some(in_rx))),
        };

        let stream_cfg = crate::config::StreamProtocolConfig {
            egress_coalesce_delay: Duration::ZERO,
            egress_backpressure_timeout: Duration::from_secs(5),
            per_peer_channel_capacity: 64,
            ..Default::default()
        };
        let (peer_egress, wire_in_rx) = crate::protocol::stream::process_stream_protocol_tile(
            crate::protocol::HoprBinaryCodec {},
            control,
            stream_cfg,
            64,
        )
        .await?;

        let (ticket, issuer) = signed_test_ticket(1)?;
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);
        let counters = PeerProtocolCounterRegistry::default();

        // Send 200 packets/peer across 4 waves of 50 (800 total > 6x the 128-slot Edge encode slab
        // and > 3x the 64-slot per-peer egress queue) through the real Poisson virtual-clock mixer.
        // Each wave stays within the 64-slot queue for draining healthy peers while overflowing the
        // stalled peer by 136 packets so any slab leak or HOL blocking deadlocks immediately.
        const WAVES: usize = 4;
        const PKTS_PER_WAVE: usize = 50;
        const PKTS_PER_PEER: usize = WAVES * PKTS_PER_WAVE;
        let path = ValidatedPath::direct(peer_keys[0], hopr_api::Address::default());
        let (mut app_in_tx, app_in_rx) =
            futures::channel::mpsc::unbounded::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>();

        let mixer_cfg = MixerConfig::new_poisson_constant_privacy(Duration::from_millis(10), 0.01, 16);
        let mut cfg = tile_config(Some(1), Some(1), false);
        if let PipelineEngine::Tile(ref mut tc) = cfg.engine {
            tc.per_peer_egress_capacity = Some(64);
        }

        let processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            NodeType::Entry,
            key,
            (futures::sink::drain(), wire_in_rx),
            (
                MultiPeerRouterEncoder {
                    destinations: Arc::new(peer_keys.clone()),
                },
                ScriptedDecoder {
                    peer: peer_keys[0],
                    next_hop: peer_keys[0],
                    session: HoprPseudonym::random(),
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: false,
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::new(AtomicUsize::new(0)),
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            futures::sink::drain(),
            futures::sink::drain(),
            cfg,
            (futures::sink::drain(), app_in_rx),
            counters.clone(),
            Some(FusedTileEgress { mixer_cfg, peer_egress }),
        );

        for wave in 0..WAVES {
            for i in 0..PKTS_PER_WAVE {
                let seq = wave * PKTS_PER_WAVE + i;
                for p in 0..4u8 {
                    let data = ApplicationData::new(10 + u64::from(p), &[(seq & 0xFF) as u8, p])?;
                    app_in_tx
                        .send((
                            ResolvedTransportRouting::forward_only(path.clone()),
                            ApplicationDataOut::with_no_packet_info(data),
                        ))
                        .await?;
                }
            }
            let target = (wave + 1) * PKTS_PER_WAVE;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let ready = peer_ids[..3]
                        .iter()
                        .all(|p| delivered.lock().get(p).map_or(0, Vec::len) >= target);
                    if ready {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .with_context(|| {
                let counts: Vec<usize> = peer_ids
                    .iter()
                    .map(|p| delivered.lock().get(p).map_or(0, Vec::len))
                    .collect();
                format!("timed out on wave {wave} (target={target}); counts={counts:?}")
            })?;
        }
        drop(app_in_tx);

        let expected_healthy = PKTS_PER_PEER * 3;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let total_healthy: usize = peer_ids[..3]
                    .iter()
                    .map(|p| delivered.lock().get(p).map_or(0, Vec::len))
                    .sum();
                if total_healthy >= expected_healthy {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| {
            let counts: Vec<usize> = peer_ids
                .iter()
                .map(|p| delivered.lock().get(p).map_or(0, Vec::len))
                .collect();
            format!("timed out waiting for healthy packets through fused Stage 3B tiles; counts={counts:?}")
        })?;

        for (i, peer_id) in peer_ids[..3].iter().enumerate() {
            let count = delivered.lock().get(peer_id).map_or(0, Vec::len);
            assert_eq!(
                count, PKTS_PER_PEER,
                "healthy peer {i} must receive every packet with zero drops"
            );
            let peer_counter = counters.get_or_create(&peer_keys[i]);
            assert_eq!(
                peer_counter.totals().0,
                PKTS_PER_PEER as u64,
                "StageMixTile must record_message_taken for every accepted Final packet for peer {i}"
            );
            assert_eq!(
                peer_counter.take_sent(),
                PKTS_PER_PEER as u64,
                "StageEncodeTile must record_message_encoded for every packet for peer {i}"
            );
        }
        assert_eq!(
            delivered.lock().get(&stalled_peer_id).map_or(0, Vec::len),
            0,
            "stalled peer never drains its stream"
        );

        processes.abort_all();
        Ok(())
    }

    #[tokio::test]
    async fn stage_3b_fused_inbound_stream_replaces_cached_route_and_reopens_after_stall_eviction() -> anyhow::Result<()>
    {
        let key = OffchainKeypair::random();
        let peer_key = *OffchainKeypair::random().public();
        let peer_id = PeerId::from(peer_key);

        let (in_tx, in_rx) = futures::channel::mpsc::unbounded();
        let delivered = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let open_counts = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let stalled_now = Arc::new(AtomicBool::new(true));
        let control = Stage3bMockControl {
            stalled_peer: Some(peer_id),
            stalled_now: Arc::clone(&stalled_now),
            delivered: Arc::clone(&delivered),
            open_counts: Arc::clone(&open_counts),
            incoming: Arc::new(parking_lot::Mutex::new(Some(in_rx))),
        };

        let stream_cfg = crate::config::StreamProtocolConfig {
            egress_coalesce_delay: Duration::ZERO,
            egress_backpressure_timeout: Duration::from_millis(60),
            frame_writer_backpressure_bytes: 1,
            per_peer_channel_capacity: 4,
            ..Default::default()
        };
        let (peer_egress, wire_in_rx) = crate::protocol::stream::process_stream_protocol_tile(
            crate::protocol::HoprBinaryCodec {},
            control,
            stream_cfg,
            4,
        )
        .await?;

        let (mut app_in_tx, app_in_rx) =
            futures::channel::mpsc::unbounded::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>();
        let (ticket, issuer) = signed_test_ticket(1)?;
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);
        let path = ValidatedPath::direct(peer_key, hopr_api::Address::default());

        let mixer_cfg = MixerConfig::new_poisson(Duration::ZERO, 0.01);
        let processes = crate::protocol::pipeline::run_packet_pipeline_inner(
            NodeType::Entry,
            key,
            (futures::sink::drain(), wire_in_rx),
            (
                MultiPeerRouterEncoder {
                    destinations: Arc::new(vec![peer_key]),
                },
                ScriptedDecoder {
                    peer: peer_key,
                    next_hop: peer_key,
                    session: HoprPseudonym::random(),
                    ticket,
                    issuer,
                },
            ),
            CountingTicketProc {
                insert_should_fail: false,
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            CountingExitProc {
                ssa_id,
                insert_calls: Arc::new(AtomicUsize::new(0)),
                ack_calls: Arc::new(AtomicUsize::new(0)),
            },
            futures::sink::drain(),
            futures::sink::drain(),
            tile_config(Some(1), Some(1), false),
            (futures::sink::drain(), app_in_rx),
            PeerProtocolCounterRegistry::default(),
            Some(FusedTileEgress { mixer_cfg, peer_egress }),
        );

        // Phase 1: send packets while the peer is stalled so the first stream opens and stalls out.
        for i in 0..8u8 {
            let data = ApplicationData::new(42u64, &[i, 0])?;
            app_in_tx
                .send((
                    ResolvedTransportRouting::forward_only(path.clone()),
                    ApplicationDataOut::with_no_packet_info(data),
                ))
                .await?;
        }

        // Wait past `egress_backpressure_timeout` (60 ms) for StallGuardSink to evict the stalled sink.
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert_eq!(open_counts.lock().get(&peer_id).copied().unwrap_or(0), 1);

        // Phase 2: peer recovers; sending a new packet must trigger reopen (1-shot retry) and deliver!
        stalled_now.store(false, Ordering::Release);
        let recovered = ApplicationData::new(42u64, &[0xAB, 0])?;
        app_in_tx
            .send((
                ResolvedTransportRouting::forward_only(path.clone()),
                ApplicationDataOut::with_no_packet_info(recovered),
            ))
            .await?;

        tokio::time::timeout(Duration::from_secs(2), async {
            while delivered.lock().get(&peer_id).map_or(0, Vec::len) < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("recovered peer did not receive packet after stall eviction + reopen")?;
        assert_eq!(open_counts.lock().get(&peer_id).copied().unwrap_or(0), 2);

        // Phase 3: deliver an inbound stream for `peer_id`; `inbound_epoch` must invalidate the
        // tile's cached route so the next packet flows over the new inbound stream.
        let (_remote_in_tx, local_in_rx) = async_channel_io::pipe();
        let (local_in_tx, mut remote_in_rx) = async_channel_io::pipe();
        in_tx.unbounded_send((
            peer_id,
            MockPeerIo {
                read: local_in_rx,
                write: local_in_tx,
                stalled: false,
            },
        ))?;
        tokio::time::sleep(Duration::from_millis(40)).await;

        let via_inbound = ApplicationData::new(42u64, &[0xCD, 0])?;
        app_in_tx
            .send((
                ResolvedTransportRouting::forward_only(path),
                ApplicationDataOut::with_no_packet_info(via_inbound),
            ))
            .await?;

        let mut inbound_buf = vec![0u8; crate::protocol::HOPR_PACKET_SIZE];
        tokio::time::timeout(
            Duration::from_secs(2),
            futures::AsyncReadExt::read_exact(&mut remote_in_rx, &mut inbound_buf),
        )
        .await
        .context("packet after inbound stream arrival was not routed over the replacement inbound stream")??;
        assert_eq!(
            open_counts.lock().get(&peer_id).copied().unwrap_or(0),
            2,
            "inbound replacement must not trigger an extra outbound open()"
        );

        processes.abort_all();
        Ok(())
    }
}
