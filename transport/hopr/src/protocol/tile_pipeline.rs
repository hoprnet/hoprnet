//! Experimental tile-based HOPR Data Plane (`decode`, `encode`, `ack_out`, `mix`, per-peer egress).
//!
//! Runs the production synchronous codecs (`HoprEncoder`, `HoprDecoder`), `PeerAckBatcher`, and
//! `hopr_transport_mixer::pool` Poisson timing wheel inside single-owner [`hopr_tile::Tile`]
//! workers connected by bounded lock-free SPSC rings and 4 KiB [`hopr_tile::SlabArena`] slots.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use hopr_api::{
    PeerId,
    types::{
        crypto::prelude::*,
        internal::{prelude::*, routing::ResolvedTransportRouting},
    },
};
use hopr_crypto_packet::HoprSurb;
use hopr_protocol_app::prelude::ApplicationDataOut;
use hopr_protocol_hopr::prelude::*;
use hopr_tile::{
    FragDesc, FragKind, FreeTx, LinkRx, LinkTx, PushError, SlabAccess, SlabOwner, TickOutcome, Tile, TileMetrics,
    TileWaker,
};
use hopr_transport_mixer::{config::MixerConfig, pool};

use crate::{protocol::pipeline::ack_batcher::PeerAckBatcher, trace_context::WithContext};

const MAX_BATCH: usize = 32;

/// Handle that lets external producers wake a parked tile once it attaches its [`TileWaker`].
pub type SharedTileWaker = Arc<OnceLock<Arc<TileWaker>>>;

type TicketSinkTx = crossfire::Tx<crossfire::spsc::Array<AckBatchMsg>>;
type TicketSinkRx = crossfire::Rx<crossfire::spsc::Array<AckBatchMsg>>;

/// Immutable lookup table mapping compact `u32` peer indices (carried in [`FragDesc::peer_idx`])
/// to `(OffchainPublicKey, PeerId)` pairs without copying 32-byte keys across rings.
#[derive(Debug, Clone)]
pub struct PeerTable {
    by_idx: Vec<(OffchainPublicKey, PeerId)>,
    by_key: HashMap<OffchainPublicKey, u32>,
}

impl PeerTable {
    /// Builds a lookup table from known peer offchain public keys.
    #[must_use]
    pub fn from_keys(keys: impl IntoIterator<Item = OffchainPublicKey>) -> Self {
        let mut by_idx = Vec::new();
        let mut by_key = HashMap::new();
        for key in keys {
            let idx = by_idx.len() as u32;
            by_key.insert(key, idx);
            by_idx.push((key, PeerId::from(key)));
        }
        Self { by_idx, by_key }
    }

    /// Returns the `(OffchainPublicKey, PeerId)` for `peer_idx`.
    #[inline]
    #[must_use]
    pub fn get(&self, peer_idx: u32) -> Option<(OffchainPublicKey, PeerId)> {
        self.by_idx.get(peer_idx as usize).copied()
    }

    /// Returns the compact index for `key`.
    #[inline]
    #[must_use]
    pub fn index_of(&self, key: &OffchainPublicKey) -> Option<u32> {
        self.by_key.get(key).copied()
    }
}

/// Outbound application packet request fed into an [`EncodeTile`].
pub struct EncodeRequest {
    /// Resolved forward or reply routing.
    pub routing: ResolvedTransportRouting<HoprSurb>,
    /// Application payload and packet signals.
    pub data: ApplicationDataOut,
    /// Monotonic timestamp (nanoseconds) when the request entered the encode queue.
    pub enqueued_ns: u64,
    /// Optional explicit peer override for synthetic multi-peer egress benchmarks.
    pub peer_override: Option<u32>,
    /// Optional caller metadata copied verbatim into [`FragDesc::meta`] (e.g. pseudonym + sequence).
    pub meta: [u8; 32],
}

/// Incoming acknowledgement batch forwarded from a [`DecodeTile`] to [`TicketTile`].
pub struct AckBatchMsg {
    /// Upstream peer that sent the acknowledgements.
    pub peer: OffchainPublicKey,
    /// Unverified acknowledgements decoded from the wire packet.
    pub acks: Vec<Acknowledgement>,
}

/// Dedicated SPHINX decoding tile owning its own input ring and calling [`PacketDecoder::decode`]
/// without sharing any thread pool with encoding.
pub struct DecodeTile<D, T> {
    name: String,
    decoder: Arc<D>,
    ticket_proc: Arc<T>,
    peers: Arc<PeerTable>,
    rx_slab: SlabAccess,
    from_net: LinkRx<FragDesc>,
    to_mix: LinkTx<FragDesc>,
    to_ack_out: LinkTx<FragDesc>,
    to_ticket: Option<(TicketSinkTx, SharedTileWaker)>,
    free_rx: FreeTx,
    stop: Arc<AtomicBool>,
    batch: [FragDesc; MAX_BATCH],
}

impl<D, T> DecodeTile<D, T> {
    /// Creates a new decode tile replica.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        decoder: Arc<D>,
        ticket_proc: Arc<T>,
        peers: Arc<PeerTable>,
        rx_slab: SlabAccess,
        from_net: LinkRx<FragDesc>,
        to_mix: LinkTx<FragDesc>,
        to_ack_out: LinkTx<FragDesc>,
        free_rx: FreeTx,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            name: name.into(),
            decoder,
            ticket_proc,
            peers,
            rx_slab,
            from_net,
            to_mix,
            to_ack_out,
            to_ticket: None,
            free_rx,
            stop,
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }

    /// Attaches a [`TicketTile`] sink so decoded acknowledgement packets are verified off the decode path.
    #[must_use]
    pub fn with_ticket_sink(mut self, tx: TicketSinkTx, waker: SharedTileWaker) -> Self {
        self.to_ticket = Some((tx, waker));
        self
    }
}

impl<D, T> Tile for DecodeTile<D, T>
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
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }

        // Bound decode batch size to keep tail latency predictable and avoid starving mix/ack rings.
        let cap = self
            .to_mix
            .available_credits()
            .min(self.to_ack_out.available_credits())
            .min(8);
        if cap == 0 {
            metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 200_000),
            };
        }

        let n = self.from_net.drain_batch(&mut self.batch[..cap]);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }

        let mut out_count = 0u64;
        for desc in &self.batch[..n] {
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
                Bytes::copy_from_slice(&slot[..usize::from(desc.len)])
            };

            match self.decoder.decode(sender_peer_id, raw_bytes) {
                Ok(IncomingPacket::Forwarded(fwd)) => {
                    if self
                        .ticket_proc
                        .insert_unacknowledged_ticket(&fwd.next_hop, fwd.ack_challenge, fwd.received_ticket)
                        .is_err()
                    {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    // Overwrite the 4 KiB slot in place with peeled next-hop bytes so the slot
                    // moves straight through mix and back to net with zero new slab allocation.
                    let fwd_len = fwd.data.len();
                    if let Ok(mut slot) = self.rx_slab.try_slot_mut(desc.slot_idx) {
                        slot[..fwd_len].copy_from_slice(&fwd.data);
                    }

                    let mut fwd_desc = *desc;
                    fwd_desc.flags = FragKind::Forward as u16;
                    fwd_desc.len = fwd_len as u16;
                    fwd_desc.peer_idx = self.peers.index_of(&fwd.next_hop).unwrap_or(desc.peer_idx);

                    if self.to_mix.try_push_no_wake(fwd_desc).is_err() {
                        let _ = self.free_rx.try_free(desc.slot_idx);
                        metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                    } else {
                        out_count += 1;
                    }

                    // Emit 32-byte HalfKey inline in FragDesc::meta without touching a slab slot.
                    let mut meta = [0u8; 32];
                    let hk = fwd.ack_key_prev_hop.as_ref();
                    let copy_len = hk.len().min(32);
                    meta[..copy_len].copy_from_slice(&hk[..copy_len]);
                    let prev_idx = self.peers.index_of(&fwd.previous_hop).unwrap_or(desc.peer_idx);
                    let ack_desc = FragDesc::inline(FragKind::HalfKey, now_ns, prev_idx, meta);
                    if self.to_ack_out.try_push_no_wake(ack_desc).is_ok() {
                        out_count += 1;
                    }
                }
                Ok(IncomingPacket::Final(fin)) => {
                    let mut meta = [0u8; 32];
                    let hk = fin.ack_key.as_ref();
                    let copy_len = hk.len().min(32);
                    meta[..copy_len].copy_from_slice(&hk[..copy_len]);
                    let prev_idx = self.peers.index_of(&fin.previous_hop).unwrap_or(desc.peer_idx);
                    let ack_desc = FragDesc::inline(FragKind::HalfKey, now_ns, prev_idx, meta);
                    let _ = self.to_ack_out.try_push_no_wake(ack_desc);
                    let _ = self.free_rx.try_free(desc.slot_idx);
                    out_count += 1;
                }
                Ok(IncomingPacket::Acknowledgement(ack_pkt)) => {
                    let _ = self.free_rx.try_free(desc.slot_idx);
                    if let Some((ref tx, ref waker)) = self.to_ticket {
                        let msg = AckBatchMsg {
                            peer: ack_pkt.previous_hop,
                            acks: ack_pkt.received_acks,
                        };
                        if tx.try_send(msg).is_ok() {
                            if let Some(w) = waker.get() {
                                w.wake_if_parked();
                            }
                            out_count += 1;
                        } else {
                            metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(_) => {
                    let _ = self.free_rx.try_free(desc.slot_idx);
                    metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if out_count > 0 {
            self.to_mix.notify_consumers();
            self.to_ack_out.notify_consumers();
            metrics.frags_out.fetch_add(out_count, Ordering::Relaxed);
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }
}

/// Dedicated SPHINX encoding and SURB-minting tile completely isolated from decode load.
pub struct EncodeTile<E> {
    name: String,
    encoder: Arc<E>,
    peers: Arc<PeerTable>,
    slab: SlabOwner,
    from_app: crossfire::Rx<crossfire::spsc::Array<EncodeRequest>>,
    app_waker: Arc<OnceLock<Arc<TileWaker>>>,
    to_mix: LinkTx<FragDesc>,
    stop: Arc<AtomicBool>,
}

impl<E> EncodeTile<E> {
    /// Creates a new encode tile replica owning its own [`SlabOwner`] and returns a waker handle
    /// the app producer can trigger after pushing an [`EncodeRequest`].
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        encoder: Arc<E>,
        peers: Arc<PeerTable>,
        slab: SlabOwner,
        from_app: crossfire::Rx<crossfire::spsc::Array<EncodeRequest>>,
        to_mix: LinkTx<FragDesc>,
        stop: Arc<AtomicBool>,
    ) -> (Self, Arc<OnceLock<Arc<TileWaker>>>) {
        let app_waker = Arc::new(OnceLock::new());
        let tile = Self {
            name: name.into(),
            encoder,
            peers,
            slab,
            from_app,
            app_waker: Arc::clone(&app_waker),
            to_mix,
            stop,
        };
        (tile, app_waker)
    }
}

impl<E> Tile for EncodeTile<E>
where
    E: PacketEncoder + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        let _ = self.app_waker.set(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }

        let mut processed = 0u32;
        while processed < 8 && self.to_mix.available_credits() > 0 {
            let Ok(req) = self.from_app.try_recv() else {
                break;
            };
            let Some(slot_idx) = self.slab.alloc() else {
                metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                break;
            };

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
                    let pkt_len = packet.data.len();
                    if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
                        slot[..pkt_len].copy_from_slice(&packet.data);
                    }
                    let mut desc = FragDesc::with_slot(
                        self.slab.owner(),
                        slot_idx,
                        pkt_len as u16,
                        FragKind::Final,
                        req.enqueued_ns,
                    );
                    desc.peer_idx = req
                        .peer_override
                        .or_else(|| self.peers.index_of(&packet.next_hop))
                        .unwrap_or(0);
                    desc.meta = req.meta;
                    if self.to_mix.try_push_no_wake(desc).is_err() {
                        self.slab.free_local(slot_idx);
                        metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                    } else {
                        processed += 1;
                    }
                }
                Err(_) => {
                    self.slab.free_local(slot_idx);
                    metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if processed > 0 {
            self.to_mix.notify_consumers();
            metrics.frags_in.fetch_add(u64::from(processed), Ordering::Relaxed);
            metrics.frags_out.fetch_add(u64::from(processed), Ordering::Relaxed);
            TickOutcome::DidWork(processed)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 200_000),
            }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.slab.reclaim();
    }
}

/// Single-owner per-peer acknowledgement batching tile wrapping [`PeerAckBatcher`].
pub struct AckOutTile<E> {
    packet_key: OffchainKeypair,
    encoder: Arc<E>,
    peers: Arc<PeerTable>,
    slab: SlabOwner,
    batcher: PeerAckBatcher,
    from_decodes: Vec<LinkRx<FragDesc>>,
    to_mix: LinkTx<FragDesc>,
    stop: Arc<AtomicBool>,
    origin: Instant,
    batch: [FragDesc; MAX_BATCH],
}

impl<E> AckOutTile<E> {
    /// Creates an outgoing acknowledgement batcher tile.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        packet_key: OffchainKeypair,
        encoder: Arc<E>,
        peers: Arc<PeerTable>,
        slab: SlabOwner,
        max_wait: Duration,
        from_decodes: Vec<LinkRx<FragDesc>>,
        to_mix: LinkTx<FragDesc>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            packet_key,
            encoder,
            peers,
            slab,
            batcher: PeerAckBatcher::new(max_wait, 64),
            from_decodes,
            to_mix,
            stop,
            origin: Instant::now(),
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }
}

impl<E: PacketEncoder> AckOutTile<E> {
    fn emit_batch(
        &mut self,
        peer: OffchainPublicKey,
        acks: Vec<WithContext<VerifiedAcknowledgement>>,
        now_ns: u64,
    ) -> bool {
        let Some(slot_idx) = self.slab.alloc() else {
            return false;
        };
        let verified: Vec<VerifiedAcknowledgement> = acks.into_iter().map(|w| w.value).collect();
        let Ok(pkt) = self.encoder.encode_acknowledgements(&verified, &peer) else {
            self.slab.free_local(slot_idx);
            return false;
        };
        let len = pkt.data.len();
        if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
            slot[..len].copy_from_slice(&pkt.data);
        }
        let mut desc = FragDesc::with_slot(self.slab.owner(), slot_idx, len as u16, FragKind::AckBatch, now_ns);
        desc.peer_idx = self.peers.index_of(&peer).unwrap_or(0);
        if self.to_mix.try_push_no_wake(desc).is_err() {
            self.slab.free_local(slot_idx);
            return false;
        }
        true
    }
}

impl<E> Tile for AckOutTile<E>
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
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }

        let now_inst = self.origin + Duration::from_nanos(now_ns);
        let mut ingested = 0u64;
        let mut flushed = 0u64;

        for idx in 0..self.from_decodes.len() {
            let n = self.from_decodes[idx].drain_batch(&mut self.batch);
            for i in 0..n {
                let desc = self.batch[i];
                let Some((peer_key, _)) = self.peers.get(desc.peer_idx) else {
                    continue;
                };
                let ack = match HalfKey::try_from(desc.meta.as_slice()) {
                    Ok(hk) => VerifiedAcknowledgement::new(hk, &self.packet_key),
                    Err(_) => VerifiedAcknowledgement::random(&self.packet_key),
                };
                if let Some((flush_peer, batch)) =
                    self.batcher
                        .push(peer_key, WithContext::new(ack, tracing::Span::none()), now_inst)
                    && self.emit_batch(flush_peer, batch, now_ns)
                {
                    flushed += 1;
                }
                ingested += 1;
            }
        }

        while let Some((flush_peer, batch)) = self.batcher.pop_expired(now_inst) {
            if self.emit_batch(flush_peer, batch, now_ns) {
                flushed += 1;
            }
        }

        if flushed > 0 {
            self.to_mix.notify_consumers();
            metrics.frags_out.fetch_add(flushed, Ordering::Relaxed);
        }
        if ingested > 0 {
            metrics.frags_in.fetch_add(ingested, Ordering::Relaxed);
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
        self.slab.reclaim();
    }
}

/// Single-owner Poisson virtual-clock mixing tile wrapping [`hopr_transport_mixer::pool`] with
/// zero mutexes and strict priority across separate SPSC input rings (acks > encode > decode).
pub struct MixTile {
    params: pool::PoissonParams,
    vclock: pool::VirtualClock,
    entries: Vec<pool::Entry<FragDesc>>,
    released: Vec<(Duration, FragDesc)>,
    from_ack_out: Option<LinkRx<FragDesc>>,
    from_encodes: Vec<LinkRx<FragDesc>>,
    from_decodes: Vec<LinkRx<FragDesc>>,
    to_net: LinkTx<FragDesc>,
    stop: Arc<AtomicBool>,
    origin: Instant,
    batch: [FragDesc; MAX_BATCH],
}

impl MixTile {
    /// Creates a lock-free single-owner Poisson mixer tile.
    #[must_use]
    pub fn new(
        cfg: &MixerConfig,
        from_ack_out: Option<LinkRx<FragDesc>>,
        from_encodes: Vec<LinkRx<FragDesc>>,
        from_decodes: Vec<LinkRx<FragDesc>>,
        to_net: LinkTx<FragDesc>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let origin = Instant::now();
        let params = pool::PoissonParams::from_mixer(cfg);
        let cap = params.capacity();
        Self {
            params,
            vclock: pool::VirtualClock::new(origin),
            entries: Vec::with_capacity(cap),
            released: Vec::with_capacity(cap.min(256)),
            from_ack_out,
            from_encodes,
            from_decodes,
            to_net,
            stop,
            origin,
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }

    fn drain_ring_into_pool(&mut self, rx_idx: usize, is_encode: bool, now_inst: Instant) -> (u64, u64) {
        let free = self.params.capacity().saturating_sub(self.entries.len());
        if free == 0 {
            return (0, 0);
        }
        let n = if is_encode {
            self.from_encodes[rx_idx].drain_batch(&mut self.batch[..free.min(MAX_BATCH)])
        } else {
            self.from_decodes[rx_idx].drain_batch(&mut self.batch[..free.min(MAX_BATCH)])
        };
        let mut accepted = 0u64;
        let mut dropped = 0u64;
        for i in 0..n {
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
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        (accepted, dropped)
    }
}

impl Tile for MixTile {
    fn name(&self) -> &str {
        "mix"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        if let Some(ref rx) = self.from_ack_out {
            rx.attach_waker(Arc::clone(waker));
        }
        for rx in &self.from_encodes {
            rx.attach_waker(Arc::clone(waker));
        }
        for rx in &self.from_decodes {
            rx.attach_waker(Arc::clone(waker));
        }
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }

        let now_inst = self.origin + Duration::from_nanos(now_ns);
        let mut ingested = 0u64;
        let mut dropped = 0u64;

        // Strict priority drain: 1) ack batches, 2) originated SURB/session packets, 3) relayed packets.
        if let Some(ref mut ack_rx) = self.from_ack_out {
            let free = self.params.capacity().saturating_sub(self.entries.len());
            if free > 0 {
                let n = ack_rx.drain_batch(&mut self.batch[..free.min(MAX_BATCH)]);
                for i in 0..n {
                    if pool::enqueue(
                        &mut self.entries,
                        &mut self.vclock,
                        &self.params,
                        now_inst,
                        now_inst,
                        self.batch[i],
                    )
                    .is_ok()
                    {
                        ingested += 1;
                    } else {
                        dropped += 1;
                    }
                }
            }
        }
        for idx in 0..self.from_encodes.len() {
            let (a, d) = self.drain_ring_into_pool(idx, true, now_inst);
            ingested += a;
            dropped += d;
        }
        for idx in 0..self.from_decodes.len() {
            let (a, d) = self.drain_ring_into_pool(idx, false, now_inst);
            ingested += a;
            dropped += d;
        }

        // Sweep due entries and publish to net egress.
        let earliest = pool::sweep(
            &mut self.entries,
            &mut self.vclock,
            &self.params,
            now_inst,
            &mut self.released,
        );

        let mut sent = 0u64;
        let mut requeued = 0usize;
        for idx in 0..self.released.len() {
            let (_, desc) = self.released[idx];
            match self.to_net.try_push_no_wake(desc) {
                Ok(_) => sent += 1,
                Err(PushError::Full(item)) => {
                    // Put back into the pool at immediate release if net egress ring is full.
                    let _ = pool::enqueue(
                        &mut self.entries,
                        &mut self.vclock,
                        &self.params,
                        now_inst,
                        now_inst,
                        item,
                    );
                    requeued += 1;
                }
                Err(PushError::Dropped) => dropped += 1,
            }
        }

        if sent > 0 {
            self.to_net.notify_consumers();
            metrics.frags_out.fetch_add(sent, Ordering::Relaxed);
        }
        if ingested > 0 {
            metrics.frags_in.fetch_add(ingested, Ordering::Relaxed);
        }
        if dropped > 0 {
            metrics.drops_backpressure.fetch_add(dropped, Ordering::Relaxed);
        }
        if requeued > 0 {
            metrics.credit_stalls.fetch_add(requeued as u64, Ordering::Relaxed);
        }

        if ingested > 0 || sent > 0 {
            TickOutcome::DidWork((ingested + sent) as u32)
        } else {
            let wait = pool::next_wake(earliest, &self.vclock, &self.params);
            let wake_ns = now_ns.saturating_add(u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX));
            TickOutcome::Idle {
                next_deadline_ns: Some(wake_ns),
            }
        }
    }
}

/// Per-peer egress demux tile isolating stalled peers via independent `DropNewest` SPSC rings.
///
/// When one peer's ring fills, only that peer's packet is dropped and its slab slot is immediately
/// returned via [`FreeTx`], preventing both head-of-line blocking and unbounded memory growth.
pub struct PerPeerEgressTile {
    from_mix: LinkRx<FragDesc>,
    peer_txs: Vec<LinkTx<FragDesc>>,
    free_by_owner: Vec<(u16, FreeTx)>,
    stop: Arc<AtomicBool>,
    batch: [FragDesc; MAX_BATCH],
}

impl PerPeerEgressTile {
    /// Creates a per-peer egress demux tile.
    #[must_use]
    pub fn new(
        from_mix: LinkRx<FragDesc>,
        peer_txs: Vec<LinkTx<FragDesc>>,
        free_by_owner: Vec<(u16, FreeTx)>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            from_mix,
            peer_txs,
            free_by_owner,
            stop,
            batch: [FragDesc::default(); MAX_BATCH],
        }
    }

    fn return_slot(&mut self, owner: u16, slot_idx: u32) {
        if let Some((_, tx)) = self.free_by_owner.iter_mut().find(|(id, _)| *id == owner) {
            let _ = tx.try_free(slot_idx);
        }
    }
}

impl Tile for PerPeerEgressTile {
    fn name(&self) -> &str {
        "net_egress"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let n = self.from_mix.drain_batch(&mut self.batch);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }

        let mut sent = 0u64;
        let mut dropped = 0u64;
        for i in 0..n {
            let desc = self.batch[i];
            let peer_i = (desc.peer_idx as usize) % self.peer_txs.len();
            match self.peer_txs[peer_i].try_push_no_wake(desc) {
                Ok(_) => sent += 1,
                Err(PushError::Dropped | PushError::Full(_)) => {
                    self.return_slot(desc.slab_owner, desc.slot_idx);
                    dropped += 1;
                }
            }
        }
        for tx in &self.peer_txs {
            tx.notify_consumers();
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        if sent > 0 {
            metrics.frags_out.fetch_add(sent, Ordering::Relaxed);
        }
        if dropped > 0 {
            metrics.drops_backpressure.fetch_add(dropped, Ordering::Relaxed);
        }
        TickOutcome::DidWork(n as u32)
    }
}

/// Ticket acknowledgement verification tile running [`UnacknowledgedTicketProcessor::acknowledge_tickets`]
/// off the [`DecodeTile`] critical path.
pub struct TicketTile<T> {
    ticket_proc: Arc<T>,
    from_decodes: Vec<TicketSinkRx>,
    waker: SharedTileWaker,
    stop: Arc<AtomicBool>,
}

impl<T> TicketTile<T> {
    /// Creates a ticket verification tile and returns its waker handle for upstream decode tiles.
    #[must_use]
    pub fn new(ticket_proc: Arc<T>, from_decodes: Vec<TicketSinkRx>, stop: Arc<AtomicBool>) -> (Self, SharedTileWaker) {
        let waker = Arc::new(OnceLock::new());
        let tile = Self {
            ticket_proc,
            from_decodes,
            waker: Arc::clone(&waker),
            stop,
        };
        (tile, waker)
    }
}

impl<T> Tile for TicketTile<T>
where
    T: UnacknowledgedTicketProcessor + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        "ticket"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        let _ = self.waker.set(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let mut processed = 0u64;
        for rx in &mut self.from_decodes {
            let mut count = 0usize;
            while count < 16 {
                let Ok(msg) = rx.try_recv() else {
                    break;
                };
                let ack_len = msg.acks.len() as u64;
                let _ = self.ticket_proc.acknowledge_tickets(msg.peer, msg.acks);
                processed += ack_len.max(1);
                count += 1;
            }
        }
        if processed > 0 {
            metrics.frags_in.fetch_add(processed, Ordering::Relaxed);
            metrics.frags_out.fetch_add(processed, Ordering::Relaxed);
            TickOutcome::DidWork(processed as u32)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 500_000),
            }
        }
    }
}
