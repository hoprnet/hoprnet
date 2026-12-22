//! Phase 2 A/B Benchmark Shootout on real SPHINX codecs (`HoprEncoder`, `HoprDecoder`,
//! `HoprUnacknowledgedTicketProcessor`, `PeerAckBatcher`, `hopr_transport_mixer::pool`).
//!
//! - **Bench B (`#8246`)**: Decode flood vs concurrent SURB-minting encode (`pix_off` and `pix_on`)
//!   comparing Tokio+Rayon (`ArbitrationConfig::Disabled` and `Enabled`) against `hopr-tile`
//!   (`ThreadedRunner`, 1D+1E and 2D+1E) on an equal 4-core CPU budget.
//! - **Bench C (`jura-dev`)**: 8-peer egress isolation with Peer 7 stalled, comparing a shared
//!   serial `MixerForwarder` egress drain (`poisson_channel`) against `MixTile` + `PerPeerEgressTile`
//!   with independent `DropNewest` per-peer rings and fixed 4 KiB slabs.

use std::{
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{SinkExt, StreamExt, channel::mpsc};
use hopr_api::{
    node::TicketEvent,
    types::{
        crypto::prelude::*,
        crypto_random::Randomizable as _,
        internal::{path::ValidatedPath, prelude::*, routing::ResolvedTransportRouting},
        primitive::prelude::HoprBalance,
    },
};
use hopr_crypto_packet::{
    HoprPixSpec, HoprSurb,
    prelude::{HoprPacket, PacketSignals},
};
use hopr_protocol_app::prelude::{ApplicationData, ApplicationDataIn, ApplicationDataOut};
use hopr_protocol_hopr::{
    HoprCodecConfig, HoprDecoder, HoprEncoder, HoprUnacknowledgedTicketProcessor, MemorySurbStore, PacketEncoder,
    SurbStoreConfig,
};
use hopr_protocol_pix::{
    DEFAULT_POLY_THRESHOLD, EntryShareGenerator, MAX_POLYS_PER_SSA, SsaGeneratorConfig, SsaIndex, SsaShareGenerator,
};
use hopr_ticket_manager::{HoprTicketFactory, MemoryStore};
use hopr_tile::{
    Clock, CooperativeConfig, CooperativeRunner, FragDesc, FragKind, FreeTx, LinkPolicy, LinkRx, LinkTx, MemoryProfile,
    Placement, SlabAccess, SlabOwner, SlabOwnerId, SpinPolicy, SystemClock, ThreadedConfig, ThreadedRunner,
    TickOutcome, Tile, TileMetrics, TileWaker, TopologyBuilder,
};
use hopr_transport::{
    protocol::{
        PacketPipelineBuilder, PacketPipelineConfig, PoolArbitrationConfig,
        tile_pipeline::{
            AckBatchMsg, AckOutTile, DecodeTile, EncodeRequest, EncodeTile, MixTile, PeerTable, PerPeerEgressTile,
            TicketTile,
        },
    },
    testing::{
        harness::{PEERS, PEERS_CHAIN},
        stubs::{StubChainApi, StubPathResolver},
    },
};
use hopr_transport_mixer::config::MixerConfig;
use hopr_utils::parallelize::cpu::ArbitrationConfig;
use libp2p::PeerId;

const WIN_PROB: f64 = 0.01;
const RING_CAP: usize = 2048;

#[derive(Debug, Clone, Copy)]
enum PixMode {
    Off,
    On,
}

impl PixMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "pix_off",
            Self::On => "pix_on",
        }
    }

    fn build(self) -> (Arc<SsaShareGenerator<HoprPixSpec>>, HoprPseudonym) {
        let pseudonym = HoprPseudonym::random();
        match self {
            Self::Off => (
                Arc::new(SsaShareGenerator::new(SsaGeneratorConfig::default())),
                pseudonym,
            ),
            Self::On => {
                let ssa_gen = SsaShareGenerator::new(SsaGeneratorConfig {
                    threshold: DEFAULT_POLY_THRESHOLD,
                    polynomials_per_ssa: MAX_POLYS_PER_SSA,
                    ..Default::default()
                });
                ssa_gen
                    .new_ssa_commitment(&pseudonym, SsaIndex::MIN)
                    .expect("pix commitment must succeed");
                (Arc::new(ssa_gen), pseudonym)
            }
        }
    }
}

fn assert_pix_budget_remaining(mode: PixMode, ssa_gen: &SsaShareGenerator<HoprPixSpec>, pseudonym: &HoprPseudonym) {
    if matches!(mode, PixMode::On) {
        let probe = hopr_api::types::crypto_random::random_bytes::<16>();
        assert!(
            ssa_gen
                .next_share(pseudonym, &probe)
                .expect("probe must not error")
                .is_some(),
            "pix_on share budget exhausted mid-run"
        );
    }
}

fn codec_config() -> HoprCodecConfig {
    HoprCodecConfig {
        outgoing_ticket_price: Some(HoprBalance::from_str("0.1 wxHOPR").expect("valid price")),
        outgoing_win_prob: Some(WinningProbability::try_from_f64(WIN_PROB).expect("valid win_prob")),
        ..Default::default()
    }
}

fn build_channel(src_idx: usize, dst_idx: usize) -> ChannelEntry {
    ChannelEntry::builder()
        .between(
            PEERS_CHAIN[src_idx].public().to_address(),
            PEERS_CHAIN[dst_idx].public().to_address(),
        )
        .balance(HoprBalance::from_str("1000000 wxHOPR").expect("valid balance"))
        .ticket_index(0)
        .status(ChannelStatus::Open)
        .epoch(1)
        .build()
        .expect("valid channel")
}

fn build_chain_api(node_idx: usize) -> StubChainApi {
    let mut builder = StubChainApi::builder()
        .me(PEERS_CHAIN[node_idx].public().to_address())
        .ticket_price(HoprBalance::from_str("0.1 wxHOPR").expect("valid price"))
        .win_prob(WinningProbability::try_from_f64(WIN_PROB).expect("valid win_prob"));

    for i in 0..PEERS.len() {
        builder = builder.peer(PEERS[i].public(), PEERS_CHAIN[i].public().to_address());
    }
    // Bidirectional channels along 0 <-> 1 <-> 2 <-> 3 <-> 4 plus 1 <-> 3 so both relay
    // (0 -> 1 -> 2 -> 3 -> 4) and originated SURB (1 -> 3 -> 4, return 4 -> 3 -> 2 -> 1) paths work.
    for i in 0..(PEERS.len() - 1) {
        builder = builder
            .channel(build_channel(i, i + 1))
            .channel(build_channel(i + 1, i));
    }
    builder = builder.channel(build_channel(1, 3)).channel(build_channel(3, 1));
    builder.build()
}

fn make_path(
    rt: &tokio::runtime::Runtime,
    chain_api: &StubChainApi,
    src_idx: usize,
    node_indices: &[usize],
) -> ValidatedPath {
    let resolver = StubPathResolver::from_chain_api(chain_api);
    let addrs: Vec<_> = node_indices
        .iter()
        .map(|&i| PEERS_CHAIN[i].public().to_address())
        .collect();
    rt.block_on(ValidatedPath::new(
        PEERS_CHAIN[src_idx].public().to_address(),
        addrs,
        &resolver,
    ))
    .expect("valid hop sequence")
}

fn read_vm_rss_kib() -> u64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

/// Pre-generates `count` unique real wire packets from PEERS[0] along `hops` (first hop PEERS[1])
/// so PEERS[1]'s ReplayFilter accepts every packet as fresh relay traffic.
fn pregenerate_relay_packets(rt: &tokio::runtime::Runtime, hops: &[usize], count: usize) -> Vec<(PeerId, Bytes)> {
    let chain_api = build_chain_api(0);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ssa_gen = SsaShareGenerator::new(SsaGeneratorConfig::default());
    let encoder = HoprEncoder::new(
        PEERS_CHAIN[0].clone(),
        chain_api.clone(),
        surb_store,
        ticket_mgr,
        Default::default(),
        ssa_gen,
        codec_config(),
    );

    let fwd_path = make_path(rt, &chain_api, 0, hops);
    let routing = ResolvedTransportRouting::forward_only(fwd_path);
    let sender_peer_id = PeerId::from(*PEERS[0].public());
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mut body = vec![0u8; 300];
        body[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let app = ApplicationData::new(1000u64, body).expect("valid app data");
        let pkt = encoder
            .encode_packet(app.to_bytes(), routing.clone(), PacketSignals::empty(), None)
            .expect("pregen encode must succeed");
        out.push((sender_peer_id, pkt.data));
    }
    out
}

/// Pre-generates real encoded acknowledgement packets from PEERS[1] back to PEERS[0]
/// matching `transport/hopr/benches/pipeline_e2e_bench.rs`.
fn pregenerate_ack_packets(count: usize) -> Vec<(PeerId, Bytes)> {
    let chain_api = build_chain_api(1);
    let ssa_gen = SsaShareGenerator::new(SsaGeneratorConfig::default());
    let ack_encoder = HoprEncoder::new(
        PEERS_CHAIN[1].clone(),
        chain_api,
        MemorySurbStore::new(SurbStoreConfig::default()),
        Arc::new(HoprTicketFactory::new(MemoryStore::default())),
        Default::default(),
        ssa_gen,
        codec_config(),
    );
    let sender_peer_id = PeerId::from(*PEERS[1].public());
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let ack = VerifiedAcknowledgement::random(&PEERS[0]);
        let pkt = ack_encoder
            .encode_acknowledgements(&[ack], PEERS[0].public())
            .expect("ack pregen must succeed");
        out.push((sender_peer_id, pkt.data));
    }
    out
}

#[derive(Debug, Clone)]
struct BenchBStats {
    label: String,
    pix: &'static str,
    surb_count: usize,
    surb_wall_ms: f64,
    surb_pps: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    relay_decoded: u64,
    relay_pps: f64,
}

fn percentile_ms(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000_000.0
}

// ---------------------------------------------------------------------------
// Bench B: Baseline (Tokio + Rayon + arbitration.rs)
// ---------------------------------------------------------------------------

fn run_bench_b_baseline(
    rt: &tokio::runtime::Runtime,
    flood_packets: &[(PeerId, Bytes)],
    pix: PixMode,
    arb: ArbitrationConfig,
    surb_count: usize,
    pacing: Duration,
) -> BenchBStats {
    let label = match arb {
        ArbitrationConfig::Disabled => "Baseline Tokio+Rayon (Arb OFF)",
        ArbitrationConfig::Enabled { .. } => "Baseline Tokio+Rayon (Arb ON)",
    };

    hopr_utils::parallelize::cpu::with_arbitration(arb);
    let (ssa_gen, pseudonym) = pix.build();
    let chain_api = build_chain_api(1);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[1].clone(),
        Default::default(),
        Default::default(),
    );

    let encoder = HoprEncoder::new(
        PEERS_CHAIN[1].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    );
    let decoder = HoprDecoder::new(
        (PEERS[1].clone(), PEERS_CHAIN[1].clone()),
        chain_api.clone(),
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    );

    // Originated SURB-minting packets go PEERS[1] -> PEERS[3] -> PEERS[4] (distinct next_hop PEERS[3])
    // while relayed flood packets go PEERS[0] -> PEERS[1] -> PEERS[2] -> PEERS[3] -> PEERS[4] (next_hop PEERS[2]).
    // That lets the wire sink cleanly separate originated SURB packets from relayed packets!
    let orig_next_hop_peer_id = PeerId::from(*PEERS[3].public());
    let relay_next_hop_peer_id = PeerId::from(*PEERS[2].public());

    let orig_routing = ResolvedTransportRouting::Forward {
        pseudonym,
        forward_path: make_path(rt, &chain_api, 1, &[3, 4]),
        return_paths: vec![make_path(rt, &chain_api, 4, &[3, 2, 1])],
    };

    let stats = rt.block_on(async {
        let (wire_in_tx, wire_in_rx) = mpsc::channel::<(PeerId, Bytes)>(RING_CAP);
        let (api_send_tx, api_send_rx) =
            mpsc::channel::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>(RING_CAP);
        let (api_recv_tx, _api_recv_rx) = mpsc::channel::<(HoprPseudonym, ApplicationDataIn)>(RING_CAP);
        let (ticket_events_tx, _ticket_events_rx) = mpsc::channel::<TicketEvent>(RING_CAP);

        let mixer_cfg = MixerConfig {
            capacity: RING_CAP,
            ..MixerConfig::new_uniform(Duration::ZERO, Duration::ZERO)
        };
        let (mixer_tx, mut mixer_rx) = hopr_transport_mixer::channel::<(PeerId, Bytes)>(mixer_cfg);

        let pipe_cfg = PacketPipelineConfig {
            arbitration: match arb {
                ArbitrationConfig::Disabled => PoolArbitrationConfig {
                    enabled: false,
                    ..Default::default()
                },
                ArbitrationConfig::Enabled {
                    occupancy_pct,
                    encode_reserve_pct,
                } => PoolArbitrationConfig {
                    enabled: true,
                    occupancy_pct,
                    encode_reserve_pct,
                },
            },
            ..Default::default()
        };

        let processes = PacketPipelineBuilder::new(PEERS[1].clone())
            .transport((mixer_tx, wire_in_rx))
            .codec((encoder, decoder))
            .api((api_recv_tx, api_send_rx))
            .with_config(pipe_cfg)
            .with_ticket_processing(ticket_proc, ticket_events_tx)
            .build_for_relay();

        let stop_flood = Arc::new(AtomicBool::new(false));
        let flood_exhausted = Arc::new(AtomicBool::new(false));
        let flood_data: Arc<Vec<(PeerId, Bytes)>> = Arc::new(flood_packets.to_vec());

        // Start continuous real SPHINX decode flood.
        let flood_handle = {
            let mut tx = wire_in_tx;
            let stop = Arc::clone(&stop_flood);
            let exh = Arc::clone(&flood_exhausted);
            let pkts = Arc::clone(&flood_data);
            tokio::spawn(async move {
                for pkt in pkts.iter() {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if tx.send(pkt.clone()).await.is_err() {
                        return;
                    }
                }
                if !stop.load(Ordering::Relaxed) {
                    exh.store(true, Ordering::Release);
                }
            })
        };

        // Track per-originated-packet enqueue time via FIFO queue (FuturesOrdered preserves order).
        let (ts_tx, mut ts_rx) = tokio::sync::mpsc::unbounded_channel::<Instant>();
        let latencies = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(surb_count)));
        let relay_count = Arc::new(AtomicU64::new(0));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Instant>();

        let collector = {
            let lats = Arc::clone(&latencies);
            let rcount = Arc::clone(&relay_count);
            tokio::spawn(async move {
                let mut orig_seen = 0usize;
                let mut done_tx = Some(done_tx);
                while let Some((peer, _bytes)) = mixer_rx.next().await {
                    if peer == orig_next_hop_peer_id {
                        if let Some(enq) = ts_rx.recv().await {
                            let lat_ns = enq.elapsed().as_nanos() as u64;
                            lats.lock().push(lat_ns);
                        }
                        orig_seen += 1;
                        if orig_seen >= surb_count
                            && let Some(tx) = done_tx.take()
                        {
                            let _ = tx.send(Instant::now());
                            break;
                        }
                    } else if peer == relay_next_hop_peer_id {
                        rcount.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        };

        // Give the decode flood 30 ms to saturate the Rayon pool before measuring SURB encode!
        tokio::time::sleep(Duration::from_millis(30)).await;
        let relay_before = relay_count.load(Ordering::Relaxed);
        let t0 = Instant::now();

        let sender = {
            let mut tx = api_send_tx;
            let routing = orig_routing.clone();
            tokio::spawn(async move {
                let mut next_tick = Instant::now();
                for i in 0..surb_count {
                    if !pacing.is_zero() {
                        next_tick += pacing;
                        let now = Instant::now();
                        if next_tick > now {
                            tokio::time::sleep(next_tick - now).await;
                        }
                    }
                    let mut body = vec![0u8; 300];
                    body[..8].copy_from_slice(&(i as u64).to_le_bytes());
                    let app = ApplicationData::new(2000u64, body).expect("app");
                    let _ = ts_tx.send(Instant::now());
                    if tx
                        .send((routing.clone(), ApplicationDataOut::with_no_packet_info(app)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };

        let t_end = done_rx.await.expect("all SURB packets must complete");
        stop_flood.store(true, Ordering::Release);
        let _ = sender.await;
        let _ = flood_handle.await;
        let _ = collector.await;
        processes.abort_all();
        assert!(
            !flood_exhausted.load(Ordering::Acquire),
            "{label}: relay flood ran out of pre-generated packets before SURB burst finished"
        );

        let wall_s = t_end.duration_since(t0).as_secs_f64();
        let relay_during = relay_count.load(Ordering::Relaxed).saturating_sub(relay_before);
        let mut lats = latencies.lock().clone();
        lats.sort_unstable();

        BenchBStats {
            label: label.to_owned(),
            pix: pix.as_str(),
            surb_count: lats.len(),
            surb_wall_ms: wall_s * 1_000.0,
            surb_pps: lats.len() as f64 / wall_s,
            p50_ms: percentile_ms(&lats, 0.50),
            p95_ms: percentile_ms(&lats, 0.95),
            p99_ms: percentile_ms(&lats, 0.99),
            max_ms: percentile_ms(&lats, 1.0),
            relay_decoded: relay_during,
            relay_pps: relay_during as f64 / wall_s,
        }
    });

    assert_pix_budget_remaining(pix, &ssa_gen, &pseudonym);
    stats
}

// ---------------------------------------------------------------------------
// Bench B: Candidate (hopr-tile ThreadedRunner, zero arbitration.rs)
// ---------------------------------------------------------------------------

struct FloodFeederTile {
    slab: SlabOwner,
    to_decodes: Vec<LinkTx<FragDesc>>,
    flood_packets: Arc<Vec<(PeerId, Bytes)>>,
    sender_peer_idx: u32,
    cursor: usize,
    rr: usize,
    exhausted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Tile for FloodFeederTile {
    fn name(&self) -> &str {
        "net_rx_flood"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        if self.cursor >= self.flood_packets.len() {
            self.exhausted.store(true, Ordering::Release);
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 1_000_000),
            };
        }
        let mut pushed = 0u32;
        while pushed < 16 && self.cursor < self.flood_packets.len() {
            let target = self.rr % self.to_decodes.len();
            if self.to_decodes[target].available_credits() == 0 {
                break;
            }
            let Some(slot_idx) = self.slab.alloc() else {
                break;
            };
            let bytes = &self.flood_packets[self.cursor].1;
            if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
                slot[..bytes.len()].copy_from_slice(bytes);
            }
            let mut desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                bytes.len() as u16,
                FragKind::RawWire,
                now_ns,
            );
            desc.peer_idx = self.sender_peer_idx;
            let _ = self.to_decodes[target].try_push_no_wake(desc);
            self.cursor += 1;
            self.rr += 1;
            pushed += 1;
        }
        if pushed > 0 {
            for tx in &self.to_decodes {
                tx.notify_consumers();
            }
            metrics.frags_out.fetch_add(u64::from(pushed), Ordering::Relaxed);
            TickOutcome::DidWork(pushed)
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

struct TileSinkCollector {
    from_mix: LinkRx<FragDesc>,
    free_by_owner: Vec<(u16, FreeTx)>,
    orig_peer_idx: u32,
    relay_peer_idx: u32,
    target_surbs: usize,
    latencies: Arc<parking_lot::Mutex<Vec<u64>>>,
    relay_count: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    done_ns: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Tile for TileSinkCollector {
    fn name(&self) -> &str {
        "net_tx_collector"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_mix.drain_batch(&mut batch);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        for desc in &batch[..n] {
            if let Some((_, ftx)) = self.free_by_owner.iter_mut().find(|(o, _)| *o == desc.slab_owner) {
                let _ = ftx.try_free(desc.slot_idx);
            }
            if desc.flags == FragKind::Final as u16 && desc.peer_idx == self.orig_peer_idx {
                let lat = now_ns.saturating_sub(desc.ts_ns);
                let mut guard = self.latencies.lock();
                guard.push(lat);
                if guard.len() >= self.target_surbs && !self.done.swap(true, Ordering::AcqRel) {
                    self.done_ns.store(now_ns, Ordering::Release);
                    self.stop.store(true, Ordering::Release);
                }
            } else if desc.flags == FragKind::Forward as u16 && desc.peer_idx == self.relay_peer_idx {
                self.relay_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }
}

fn run_bench_b_tile(
    rt: &tokio::runtime::Runtime,
    flood_packets: &[(PeerId, Bytes)],
    pix: PixMode,
    decode_replicas: usize,
    surb_count: usize,
    pacing: Duration,
) -> BenchBStats {
    let label = format!("Tile ({decode_replicas}D + 1E + 1C = {} threads)", decode_replicas + 2);
    let (ssa_gen, pseudonym) = pix.build();
    let chain_api = build_chain_api(1);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = Arc::new(HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[1].clone(),
        Default::default(),
        Default::default(),
    ));

    let encoder = Arc::new(HoprEncoder::new(
        PEERS_CHAIN[1].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    ));
    let decoder = Arc::new(HoprDecoder::new(
        (PEERS[1].clone(), PEERS_CHAIN[1].clone()),
        chain_api.clone(),
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    ));

    let peers = Arc::new(PeerTable::from_keys(PEERS.iter().map(|kp| *kp.public())));
    let orig_routing = ResolvedTransportRouting::Forward {
        pseudonym,
        forward_path: make_path(rt, &chain_api, 1, &[3, 4]),
        return_paths: vec![make_path(rt, &chain_api, 4, &[3, 2, 1])],
    };

    let clock = Arc::new(SystemClock::new());
    let stop = Arc::new(AtomicBool::new(false));
    let flood_exhausted = Arc::new(AtomicBool::new(false));
    let latencies = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(surb_count)));
    let relay_count = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let done_ns = Arc::new(AtomicU64::new(0));

    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (mut net_rx_slab, net_rx_access) = builder.add_slab(SlabOwnerId(0), 2048).expect("rx slab");
    let (mut enc_slab, _enc_access) = builder.add_slab(SlabOwnerId(1), 1024).expect("enc slab");
    let (mut ack_slab, _ack_access) = builder.add_slab(SlabOwnerId(2), 512).expect("ack slab");

    let mut decode_in_txs = Vec::with_capacity(decode_replicas);
    let mut decode_to_mix_rxs = Vec::with_capacity(decode_replicas);
    let mut decode_to_ack_rxs = Vec::with_capacity(decode_replicas);

    for i in 0..decode_replicas {
        let (in_tx, in_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("net->decode{i}"), RING_CAP, LinkPolicy::Reliable)
            .expect("net->decode");
        let (fwd_tx, fwd_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("decode{i}->mix"), RING_CAP, LinkPolicy::Reliable)
            .expect("decode->mix");
        let (ack_tx, ack_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("decode{i}->ack"), RING_CAP, LinkPolicy::DropNewest)
            .expect("decode->ack");
        let free_rx = net_rx_slab
            .add_return_ring(&format!("decode{i}"), 2048)
            .expect("free_rx");

        decode_in_txs.push(in_tx);
        decode_to_mix_rxs.push(fwd_rx);
        decode_to_ack_rxs.push(ack_rx);

        builder
            .add_tile(
                DecodeTile::new(
                    format!("decode-{i}"),
                    Arc::clone(&decoder),
                    Arc::clone(&ticket_proc),
                    Arc::clone(&peers),
                    net_rx_access.clone(),
                    in_rx,
                    fwd_tx,
                    ack_tx,
                    free_rx,
                    Arc::clone(&stop),
                ),
                Placement::CooperativeGroup(i as u8),
            )
            .expect("add decode tile");
    }

    let (app_tx, app_rx) = crossfire::spsc::bounded_blocking::<EncodeRequest>(RING_CAP);
    let (enc_to_mix_tx, enc_to_mix_rx) = builder
        .add_spsc_link::<FragDesc>("encode0->mix", RING_CAP, LinkPolicy::Reliable)
        .expect("enc->mix");
    let (ack_to_mix_tx, ack_to_mix_rx) = builder
        .add_spsc_link::<FragDesc>("ack->mix", 512, LinkPolicy::DropNewest)
        .expect("ack->mix");
    let (mix_to_net_tx, mix_to_net_rx) = builder
        .add_spsc_link::<FragDesc>("mix->net", RING_CAP, LinkPolicy::Reliable)
        .expect("mix->net");

    let free_net_from_sink = net_rx_slab.add_return_ring("sink", 2048).expect("free net");
    let free_enc_from_sink = enc_slab.add_return_ring("sink", 1024).expect("free enc");
    let free_ack_from_sink = ack_slab.add_return_ring("sink", 512).expect("free ack");

    let (encode_tile, app_waker) = EncodeTile::new(
        "encode-0",
        Arc::clone(&encoder),
        Arc::clone(&peers),
        enc_slab,
        app_rx,
        enc_to_mix_tx,
        Arc::clone(&stop),
    );
    builder
        .add_tile(encode_tile, Placement::CooperativeGroup(decode_replicas as u8))
        .expect("add encode tile");

    // Pack the non-crypto plumbing tiles (ack_out, mix, flood feeder, sink collector) onto one
    // cooperative thread so 2D + 1E + 1C uses exactly 4 OS threads (matching Baseline's 2T + 2R).
    let coop = Placement::CooperativeGroup((decode_replicas + 1) as u8);

    builder
        .add_tile(
            AckOutTile::new(
                PEERS[1].clone(),
                Arc::clone(&encoder),
                Arc::clone(&peers),
                ack_slab,
                Duration::from_millis(50),
                decode_to_ack_rxs,
                ack_to_mix_tx,
                Arc::clone(&stop),
            ),
            coop,
        )
        .expect("add ack_out");

    let mixer_cfg = MixerConfig {
        capacity: RING_CAP,
        ..MixerConfig::new_poisson(Duration::ZERO, 0.01)
    };
    builder
        .add_tile(
            MixTile::new(
                &mixer_cfg,
                Some(ack_to_mix_rx),
                vec![enc_to_mix_rx],
                decode_to_mix_rxs,
                mix_to_net_tx,
                Arc::clone(&stop),
            ),
            coop,
        )
        .expect("add mix");

    builder
        .add_tile(
            FloodFeederTile {
                slab: net_rx_slab,
                to_decodes: decode_in_txs,
                flood_packets: Arc::new(flood_packets.to_vec()),
                sender_peer_idx: 0,
                cursor: 0,
                rr: 0,
                exhausted: Arc::clone(&flood_exhausted),
                stop: Arc::clone(&stop),
            },
            coop,
        )
        .expect("add feeder");

    builder
        .add_tile(
            TileSinkCollector {
                from_mix: mix_to_net_rx,
                free_by_owner: vec![
                    (0, free_net_from_sink),
                    (1, free_enc_from_sink),
                    (2, free_ack_from_sink),
                ],
                orig_peer_idx: 3,
                relay_peer_idx: 2,
                target_surbs: surb_count,
                latencies: Arc::clone(&latencies),
                relay_count: Arc::clone(&relay_count),
                done: Arc::clone(&done),
                done_ns: Arc::clone(&done_ns),
                stop: Arc::clone(&stop),
            },
            coop,
        )
        .expect("add sink");

    let topology = builder.build().expect("valid tile topology");
    let runner = CooperativeRunner::start_with_clock(topology, CooperativeConfig::default(), Arc::clone(&clock))
        .expect("start cooperative runner");
    assert_eq!(
        runner.thread_count(),
        decode_replicas + 2,
        "tile topology must use exact decode_replicas + 1 encode + 1 coop OS threads"
    );

    // Let decode flood saturate its cores for 30 ms before injecting SURB encode burst.
    std::thread::sleep(Duration::from_millis(30));
    let relay_before = relay_count.load(Ordering::Relaxed);
    let t0_ns = clock.now_ns();

    let mut next_tick = Instant::now();
    for i in 0..surb_count {
        if !pacing.is_zero() {
            next_tick += pacing;
            let now = Instant::now();
            if next_tick > now {
                std::thread::sleep(next_tick - now);
            }
        }
        let mut body = vec![0u8; 300];
        body[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let app = ApplicationData::new(2000u64, body).expect("app");
        let req = EncodeRequest {
            routing: orig_routing.clone(),
            data: ApplicationDataOut::with_no_packet_info(app),
            enqueued_ns: clock.now_ns(),
            peer_override: Some(3),
            meta: [0u8; 32],
        };
        app_tx.send(req).expect("send encode req");
        if let Some(w) = app_waker.get() {
            w.wake_if_parked();
        }
    }

    while !done.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let end_ns = done_ns.load(Ordering::Acquire);
    let relay_during = relay_count.load(Ordering::Relaxed).saturating_sub(relay_before);
    runner.stop_and_join().expect("clean shutdown");
    assert!(
        !flood_exhausted.load(Ordering::Acquire),
        "{label}: relay flood ran out of pre-generated packets before SURB burst finished"
    );

    assert_pix_budget_remaining(pix, &ssa_gen, &pseudonym);

    let wall_s = (end_ns.saturating_sub(t0_ns) as f64) / 1_000_000_000.0;
    let mut lats = latencies.lock().clone();
    lats.sort_unstable();

    BenchBStats {
        label,
        pix: pix.as_str(),
        surb_count: lats.len(),
        surb_wall_ms: wall_s * 1_000.0,
        surb_pps: lats.len() as f64 / wall_s,
        p50_ms: percentile_ms(&lats, 0.50),
        p95_ms: percentile_ms(&lats, 0.95),
        p99_ms: percentile_ms(&lats, 0.99),
        max_ms: percentile_ms(&lats, 1.0),
        relay_decoded: relay_during,
        relay_pps: relay_during as f64 / wall_s,
    }
}

// ---------------------------------------------------------------------------
// Bench C: jura-dev Stalled Peer Egress Isolation (8 peers, Peer 7 stalled)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BenchCStats {
    label: String,
    healthy_delivered: u64,
    healthy_expected: u64,
    wall_ms: f64,
    healthy_pps: f64,
    healthy_p50_ms: f64,
    healthy_p99_ms: f64,
    stalled_drops: u64,
    peak_in_flight: usize,
}

#[derive(Debug, Clone, Copy)]
enum EgressOverflowMode {
    BlockingTimeout(Duration),
    TrySendDropNewest,
}

fn run_bench_c_baseline(
    rt: &tokio::runtime::Runtime,
    packets_per_peer: usize,
    real_wire_bytes: &Bytes,
    mode: EgressOverflowMode,
) -> BenchCStats {
    const PEER_COUNT: usize = 8;
    const STALLED_PEER: usize = 7;
    const PEER_CHAN_CAP: usize = 64;

    let label = match mode {
        EgressOverflowMode::BlockingTimeout(d) => {
            format!("Pre-fix Poisson + Serial Egress ({} ms stall timeout)", d.as_millis())
        }
        EgressOverflowMode::TrySendDropNewest => "Current main Poisson + crossfire try_send (DropNewest)".to_owned(),
    };

    let total_packets = packets_per_peer * PEER_COUNT;
    let expected_healthy = (packets_per_peer * (PEER_COUNT - 1)) as u64;
    let payload = real_wire_bytes.clone();

    rt.block_on(async {
        let mixer_cfg = MixerConfig {
            capacity: RING_CAP,
            ..MixerConfig::new_poisson_constant_privacy(Duration::from_millis(20), 0.01, 64)
        };
        let (mixer_tx, mut mixer_rx) = hopr_transport_mixer::poisson_channel::<(usize, Instant, Bytes)>(mixer_cfg);

        // Per-peer bounded egress channels (Peers 0..6 drain immediately, Peer 7 never drains).
        let mut peer_txs = Vec::with_capacity(PEER_COUNT);
        let healthy_delivered = Arc::new(AtomicU64::new(0));
        let healthy_lats = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(
            expected_healthy as usize,
        )));
        let mut drain_handles = Vec::new();
        let mut stalled_rx_holder = None;

        for p in 0..PEER_COUNT {
            let (tx, rx) = crossfire::mpsc::bounded_async::<(Instant, Bytes)>(PEER_CHAN_CAP);
            peer_txs.push(tx);
            if p == STALLED_PEER {
                stalled_rx_holder = Some(rx);
            } else {
                let deliv = Arc::clone(&healthy_delivered);
                let lats = Arc::clone(&healthy_lats);
                drain_handles.push(tokio::spawn(async move {
                    while let Ok((sent_at, _bytes)) = rx.recv().await {
                        lats.lock().push(sent_at.elapsed().as_nanos() as u64);
                        deliv.fetch_add(1, Ordering::Relaxed);
                    }
                }));
            }
        }

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let stalled_drops = Arc::new(AtomicU64::new(0));

        let t0 = Instant::now();

        let drain_task = {
            let infl = Arc::clone(&in_flight);
            let drops = Arc::clone(&stalled_drops);
            tokio::spawn(async move {
                while let Some((peer, sent_at, bytes)) = mixer_rx.next().await {
                    infl.fetch_sub(1, Ordering::Relaxed);
                    let tx = &peer_txs[peer];
                    match mode {
                        EgressOverflowMode::BlockingTimeout(timeout) => {
                            match tokio::time::timeout(timeout, tx.send((sent_at, bytes))).await {
                                Ok(Ok(())) => {}
                                _ => {
                                    drops.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        EgressOverflowMode::TrySendDropNewest => {
                            if tx.try_send((sent_at, bytes)).is_err() {
                                drops.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            })
        };

        for i in 0..total_packets {
            let peer = i % PEER_COUNT;
            let cur = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            peak_in_flight.fetch_max(cur, Ordering::Relaxed);
            mixer_tx
                .send((peer, Instant::now(), payload.clone()))
                .expect("mixer send");
        }
        drop(mixer_tx);
        let _ = drain_task.await;
        // `drain_task` dropped `peer_txs`, so every healthy peer pump exits cleanly once drained.
        for h in drain_handles {
            let _ = h.await;
        }
        let wall_s = t0.elapsed().as_secs_f64();
        drop(stalled_rx_holder);

        let mut lats = healthy_lats.lock().clone();
        lats.sort_unstable();

        let delivered = healthy_delivered.load(Ordering::Relaxed);
        BenchCStats {
            label,
            healthy_delivered: delivered,
            healthy_expected: expected_healthy,
            wall_ms: wall_s * 1_000.0,
            healthy_pps: delivered as f64 / wall_s,
            healthy_p50_ms: percentile_ms(&lats, 0.50),
            healthy_p99_ms: percentile_ms(&lats, 0.99),
            stalled_drops: stalled_drops.load(Ordering::Relaxed),
            peak_in_flight: peak_in_flight.load(Ordering::Relaxed),
        }
    })
}

struct HealthyPeersSinkTile {
    peer_rxs: Vec<LinkRx<FragDesc>>,
    free_tx: FreeTx,
    expected: u64,
    delivered: u64,
    lats: Arc<parking_lot::Mutex<Vec<u64>>>,
    done: Arc<AtomicBool>,
    done_ns: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Tile for HealthyPeersSinkTile {
    fn name(&self) -> &str {
        "healthy_peers"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        for rx in &self.peer_rxs {
            rx.attach_waker(Arc::clone(waker));
        }
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let mut batch = [FragDesc::default(); 32];
        let mut total = 0u32;
        for rx in &mut self.peer_rxs {
            let n = rx.drain_batch(&mut batch);
            for desc in &batch[..n] {
                self.lats.lock().push(now_ns.saturating_sub(desc.ts_ns));
                let _ = self.free_tx.try_free(desc.slot_idx);
                self.delivered += 1;
                total += 1;
            }
        }
        if total > 0 {
            metrics.frags_in.fetch_add(u64::from(total), Ordering::Relaxed);
            if self.delivered >= self.expected && !self.done.swap(true, Ordering::AcqRel) {
                self.done_ns.store(now_ns, Ordering::Release);
                self.stop.store(true, Ordering::Release);
            }
            TickOutcome::DidWork(total)
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

struct BurstProducerTile {
    slab: SlabOwner,
    slab_access: SlabAccess,
    to_mix: LinkTx<FragDesc>,
    payload: Bytes,
    total_packets: usize,
    peer_count: usize,
    sent: usize,
    peak_in_use: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Tile for BurstProducerTile {
    fn name(&self) -> &str {
        "burst_producer"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        self.peak_in_use.fetch_max(self.slab_access.in_use(), Ordering::Relaxed);
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        if self.sent >= self.total_packets {
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 1_000_000),
            };
        }
        let mut pushed = 0u32;
        while pushed < 32 && self.sent < self.total_packets && self.to_mix.available_credits() > 0 {
            let Some(slot_idx) = self.slab.alloc() else {
                break;
            };
            if let Ok(mut slot) = self.slab.try_slot_mut(slot_idx) {
                slot[..self.payload.len()].copy_from_slice(&self.payload);
            }
            let mut desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                self.payload.len() as u16,
                FragKind::Forward,
                now_ns,
            );
            desc.peer_idx = (self.sent % self.peer_count) as u32;
            let _ = self.to_mix.try_push_no_wake(desc);
            self.sent += 1;
            pushed += 1;
        }
        self.peak_in_use.fetch_max(self.slab_access.in_use(), Ordering::Relaxed);
        if pushed > 0 {
            self.to_mix.notify_consumers();
            metrics.frags_out.fetch_add(u64::from(pushed), Ordering::Relaxed);
            TickOutcome::DidWork(pushed)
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

fn run_bench_c_tile(packets_per_peer: usize, real_wire_bytes: &Bytes) -> BenchCStats {
    const PEER_COUNT: usize = 8;
    const STALLED_PEER: usize = 7;
    const PEER_RING_CAP: usize = 64;

    let total_packets = packets_per_peer * PEER_COUNT;
    let expected_healthy = (packets_per_peer * (PEER_COUNT - 1)) as u64;

    let clock = Arc::new(SystemClock::new());
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let done_ns = Arc::new(AtomicU64::new(0));
    let healthy_lats = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(
        expected_healthy as usize,
    )));
    let peak_in_use = Arc::new(AtomicUsize::new(0));

    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (mut slab, slab_access) = builder.add_slab(SlabOwnerId(0), 2048).expect("slab");
    let free_from_egress = slab.add_return_ring("egress", 2048).expect("free egress");
    let free_from_healthy = slab.add_return_ring("healthy", 2048).expect("free healthy");

    let (prod_tx, prod_rx) = builder
        .add_spsc_link::<FragDesc>("prod->mix", RING_CAP, LinkPolicy::Reliable)
        .expect("prod->mix");
    let (mix_tx, mix_rx) = builder
        .add_spsc_link::<FragDesc>("mix->egress", RING_CAP, LinkPolicy::Reliable)
        .expect("mix->egress");

    let mut peer_txs = Vec::with_capacity(PEER_COUNT);
    let mut healthy_rxs = Vec::with_capacity(PEER_COUNT - 1);
    let mut stalled_rx_holder = None;
    for p in 0..PEER_COUNT {
        let (tx, rx) = builder
            .add_spsc_link::<FragDesc>(&format!("egress->peer{p}"), PEER_RING_CAP, LinkPolicy::DropNewest)
            .expect("peer ring");
        peer_txs.push(tx);
        if p == STALLED_PEER {
            stalled_rx_holder = Some(rx);
        } else {
            healthy_rxs.push(rx);
        }
    }

    builder
        .add_tile(
            BurstProducerTile {
                slab,
                slab_access,
                to_mix: prod_tx,
                payload: real_wire_bytes.clone(),
                total_packets,
                peer_count: PEER_COUNT,
                sent: 0,
                peak_in_use: Arc::clone(&peak_in_use),
                stop: Arc::clone(&stop),
            },
            Placement::Dedicated { core: None },
        )
        .expect("add producer");

    let mixer_cfg = MixerConfig {
        capacity: RING_CAP,
        ..MixerConfig::new_poisson_constant_privacy(Duration::from_millis(20), 0.01, 64)
    };
    builder
        .add_tile(
            MixTile::new(&mixer_cfg, None, vec![prod_rx], vec![], mix_tx, Arc::clone(&stop)),
            Placement::Dedicated { core: None },
        )
        .expect("add mix");

    builder
        .add_tile(
            PerPeerEgressTile::new(mix_rx, peer_txs, vec![(0, free_from_egress)], Arc::clone(&stop)),
            Placement::Dedicated { core: None },
        )
        .expect("add egress");

    builder
        .add_tile(
            HealthyPeersSinkTile {
                peer_rxs: healthy_rxs,
                free_tx: free_from_healthy,
                expected: expected_healthy,
                delivered: 0,
                lats: Arc::clone(&healthy_lats),
                done: Arc::clone(&done),
                done_ns: Arc::clone(&done_ns),
                stop: Arc::clone(&stop),
            },
            Placement::Dedicated { core: None },
        )
        .expect("add healthy sink");

    let topology = builder.build().expect("valid topology");
    let t0_ns = clock.now_ns();
    let runner = ThreadedRunner::start_with_clock(
        topology,
        ThreadedConfig {
            spin_policy: SpinPolicy::Adaptive {
                budget: Duration::from_micros(50),
            },
            ..Default::default()
        },
        Arc::clone(&clock),
    )
    .expect("start runner");

    let metrics = runner.metrics();
    while !done.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let end_ns = done_ns.load(Ordering::Acquire);
    let stalled_drops = metrics
        .snapshot_of("net_egress")
        .expect("egress snap")
        .drops_backpressure;
    runner.stop_and_join().expect("clean shutdown");
    drop(stalled_rx_holder);

    let wall_s = (end_ns.saturating_sub(t0_ns) as f64) / 1_000_000_000.0;
    let mut lats = healthy_lats.lock().clone();
    lats.sort_unstable();

    BenchCStats {
        label: "Tile MixTile + PerPeerEgressTile (DropNewest, 4 KiB slab)".to_owned(),
        healthy_delivered: expected_healthy,
        healthy_expected: expected_healthy,
        wall_ms: wall_s * 1_000.0,
        healthy_pps: expected_healthy as f64 / wall_s,
        healthy_p50_ms: percentile_ms(&lats, 0.50),
        healthy_p99_ms: percentile_ms(&lats, 0.99),
        stalled_drops,
        peak_in_flight: peak_in_use.load(Ordering::Relaxed),
    }
}

// ---------------------------------------------------------------------------
// Bench A: Pure Relay Forwarding A/B (1-hop & 3-hop, 0 ms & 50 ms Poisson)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BenchAStats {
    label: String,
    hops: usize,
    mixer_mode: &'static str,
    forwarded: u64,
    wall_ms: f64,
    relay_pps: f64,
    p50_ms: f64,
    p99_ms: f64,
    p999_ms: f64,
    rss_kib: u64,
    rss_delta_kib: i64,
}

fn bench_a_mixer_config(poisson_50ms: bool) -> (&'static str, MixerConfig) {
    if poisson_50ms {
        (
            "50ms-poisson",
            MixerConfig {
                capacity: RING_CAP,
                ..MixerConfig::new_poisson_constant_privacy(Duration::from_millis(50), 0.01, 64)
            },
        )
    } else {
        (
            "0ms-pass",
            MixerConfig {
                capacity: RING_CAP,
                ..MixerConfig::new_poisson(Duration::ZERO, 0.01)
            },
        )
    }
}

fn run_bench_a_baseline(
    rt: &tokio::runtime::Runtime,
    relay_packets: &[(PeerId, Bytes)],
    hops: usize,
    poisson_50ms: bool,
) -> BenchAStats {
    let (mixer_mode, mixer_cfg) = bench_a_mixer_config(poisson_50ms);
    let target = relay_packets.len();
    let rss_before = read_vm_rss_kib();

    hopr_utils::parallelize::cpu::with_arbitration(ArbitrationConfig::Disabled);
    let (ssa_gen, _) = PixMode::Off.build();
    let chain_api = build_chain_api(1);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[1].clone(),
        Default::default(),
        Default::default(),
    );
    let encoder = HoprEncoder::new(
        PEERS_CHAIN[1].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    );
    let decoder = HoprDecoder::new(
        (PEERS[1].clone(), PEERS_CHAIN[1].clone()),
        chain_api,
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    );
    let relay_next_hop_peer_id = PeerId::from(*PEERS[2].public());

    let (wall_s, mut lats, forwarded) = rt.block_on(async {
        let (wire_in_tx, wire_in_rx) = mpsc::channel::<(PeerId, Bytes)>(RING_CAP);
        let (_api_send_tx, api_send_rx) = mpsc::channel::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>(64);
        let (api_recv_tx, _api_recv_rx) = mpsc::channel::<(HoprPseudonym, ApplicationDataIn)>(64);
        let (ticket_events_tx, _ticket_events_rx) = mpsc::channel::<TicketEvent>(64);

        let (mixer_tx, mut mixer_rx) = hopr_transport_mixer::poisson_channel::<(PeerId, Bytes)>(mixer_cfg);
        let pipe_cfg = PacketPipelineConfig {
            arbitration: PoolArbitrationConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let processes = PacketPipelineBuilder::new(PEERS[1].clone())
            .transport((mixer_tx, wire_in_rx))
            .codec((encoder, decoder))
            .api((api_recv_tx, api_send_rx))
            .with_config(pipe_cfg)
            .with_ticket_processing(ticket_proc, ticket_events_tx)
            .build_for_relay();

        let (ts_tx, mut ts_rx) = tokio::sync::mpsc::unbounded_channel::<Instant>();
        let pkts: Arc<Vec<(PeerId, Bytes)>> = Arc::new(relay_packets.to_vec());
        let lats = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(target)));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<(Instant, u64)>();

        let collector = {
            let lats = Arc::clone(&lats);
            tokio::spawn(async move {
                let mut seen = 0u64;
                while let Some((peer, _bytes)) = mixer_rx.next().await {
                    if peer == relay_next_hop_peer_id {
                        if let Some(enq) = ts_rx.recv().await {
                            lats.lock().push(enq.elapsed().as_nanos() as u64);
                        }
                        seen += 1;
                        if seen as usize >= target {
                            let _ = done_tx.send((Instant::now(), seen));
                            break;
                        }
                    }
                }
            })
        };

        let t0 = Instant::now();
        let feeder = {
            let mut tx = wire_in_tx;
            let pkts = Arc::clone(&pkts);
            tokio::spawn(async move {
                for pkt in pkts.iter() {
                    let _ = ts_tx.send(Instant::now());
                    if tx.send(pkt.clone()).await.is_err() {
                        break;
                    }
                }
            })
        };

        let (t_end, seen) = done_rx.await.expect("all relay packets must forward");
        let _ = feeder.await;
        let _ = collector.await;
        processes.abort_all();

        let lats = lats.lock().clone();
        (t_end.duration_since(t0).as_secs_f64(), lats, seen)
    });

    let rss_after = read_vm_rss_kib();
    lats.sort_unstable();
    BenchAStats {
        label: "Baseline Tokio+Rayon (2T + 2R = 4 thr)".to_owned(),
        hops,
        mixer_mode,
        forwarded,
        wall_ms: wall_s * 1_000.0,
        relay_pps: forwarded as f64 / wall_s,
        p50_ms: percentile_ms(&lats, 0.50),
        p99_ms: percentile_ms(&lats, 0.99),
        p999_ms: percentile_ms(&lats, 0.999),
        rss_kib: rss_after,
        rss_delta_kib: rss_after as i64 - rss_before as i64,
    }
}

struct RelaySinkTile {
    from_mix: LinkRx<FragDesc>,
    free_by_owner: Vec<(u16, FreeTx)>,
    relay_peer_idx: u32,
    target: usize,
    seen: usize,
    lats: Arc<parking_lot::Mutex<Vec<u64>>>,
    done: Arc<AtomicBool>,
    done_ns: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Tile for RelaySinkTile {
    fn name(&self) -> &str {
        "relay_sink"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_mix.drain_batch(&mut batch);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        for desc in &batch[..n] {
            if let Some((_, ftx)) = self.free_by_owner.iter_mut().find(|(o, _)| *o == desc.slab_owner) {
                let _ = ftx.try_free(desc.slot_idx);
            }
            if desc.flags == FragKind::Forward as u16 && desc.peer_idx == self.relay_peer_idx {
                self.lats.lock().push(now_ns.saturating_sub(desc.ts_ns));
                self.seen += 1;
                if self.seen >= self.target && !self.done.swap(true, Ordering::AcqRel) {
                    self.done_ns.store(now_ns, Ordering::Release);
                    self.stop.store(true, Ordering::Release);
                }
            }
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }
}

fn run_bench_a_tile(
    relay_packets: &[(PeerId, Bytes)],
    hops: usize,
    poisson_50ms: bool,
    decode_replicas: usize,
    with_idle_encode: bool,
) -> BenchAStats {
    let (mixer_mode, mixer_cfg) = bench_a_mixer_config(poisson_50ms);
    let target = relay_packets.len();
    let expected_threads = decode_replicas + usize::from(with_idle_encode) + 1;
    let label = if with_idle_encode {
        format!("Tile ({decode_replicas}D + 1E + 1C = {expected_threads} thr, mixed)")
    } else {
        format!("Tile ({decode_replicas}D + 1C = {expected_threads} thr, relay)")
    };
    let rss_before = read_vm_rss_kib();

    let (ssa_gen, _) = PixMode::Off.build();
    let chain_api = build_chain_api(1);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = Arc::new(HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[1].clone(),
        Default::default(),
        Default::default(),
    ));
    let encoder = Arc::new(HoprEncoder::new(
        PEERS_CHAIN[1].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    ));
    let decoder = Arc::new(HoprDecoder::new(
        (PEERS[1].clone(), PEERS_CHAIN[1].clone()),
        chain_api,
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    ));
    let peers = Arc::new(PeerTable::from_keys(PEERS.iter().map(|kp| *kp.public())));

    let clock = Arc::new(SystemClock::new());
    let stop = Arc::new(AtomicBool::new(false));
    let exhausted = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let done_ns = Arc::new(AtomicU64::new(0));
    let lats = Arc::new(parking_lot::Mutex::new(Vec::<u64>::with_capacity(target)));

    let per_decode_ring = (RING_CAP / decode_replicas.max(1)).next_power_of_two().clamp(256, 1024);
    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (mut net_rx_slab, net_rx_access) = builder.add_slab(SlabOwnerId(0), 2048).expect("rx slab");
    let (mut ack_slab, _ack_access) = builder.add_slab(SlabOwnerId(2), 512).expect("ack slab");

    let mut decode_in_txs = Vec::with_capacity(decode_replicas);
    let mut decode_to_mix_rxs = Vec::with_capacity(decode_replicas);
    let mut decode_to_ack_rxs = Vec::with_capacity(decode_replicas);
    for i in 0..decode_replicas {
        let (in_tx, in_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("net->decode{i}"), per_decode_ring, LinkPolicy::Reliable)
            .expect("net->decode");
        let (fwd_tx, fwd_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("decode{i}->mix"), per_decode_ring, LinkPolicy::Reliable)
            .expect("decode->mix");
        let (ack_tx, ack_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("decode{i}->ack"), per_decode_ring, LinkPolicy::DropNewest)
            .expect("decode->ack");
        let free_rx = net_rx_slab
            .add_return_ring(&format!("decode{i}"), 2048)
            .expect("free_rx");
        decode_in_txs.push(in_tx);
        decode_to_mix_rxs.push(fwd_rx);
        decode_to_ack_rxs.push(ack_rx);

        builder
            .add_tile(
                DecodeTile::new(
                    format!("decode-{i}"),
                    Arc::clone(&decoder),
                    Arc::clone(&ticket_proc),
                    Arc::clone(&peers),
                    net_rx_access.clone(),
                    in_rx,
                    fwd_tx,
                    ack_tx,
                    free_rx,
                    Arc::clone(&stop),
                ),
                Placement::CooperativeGroup(i as u8),
            )
            .expect("add decode");
    }

    let mut enc_to_mix_rxs = Vec::new();
    let _idle_app_tx_guard = if with_idle_encode {
        let (enc_slab, _) = builder.add_slab(SlabOwnerId(1), 512).expect("enc slab");
        let (app_tx, app_rx) = crossfire::spsc::bounded_blocking::<EncodeRequest>(64);
        let (enc_tx, enc_rx) = builder
            .add_spsc_link::<FragDesc>("encode0->mix", 64, LinkPolicy::Reliable)
            .expect("enc->mix");
        let (enc_tile, _waker) = EncodeTile::new(
            "encode-0",
            Arc::clone(&encoder),
            Arc::clone(&peers),
            enc_slab,
            app_rx,
            enc_tx,
            Arc::clone(&stop),
        );
        builder
            .add_tile(enc_tile, Placement::CooperativeGroup(decode_replicas as u8))
            .expect("add idle encode");
        enc_to_mix_rxs.push(enc_rx);
        Some(app_tx)
    } else {
        None
    };

    let coop_group = (decode_replicas + usize::from(with_idle_encode)) as u8;
    let coop = Placement::CooperativeGroup(coop_group);

    let (ack_to_mix_tx, ack_to_mix_rx) = builder
        .add_spsc_link::<FragDesc>("ack->mix", 512, LinkPolicy::DropNewest)
        .expect("ack->mix");
    let (mix_to_net_tx, mix_to_net_rx) = builder
        .add_spsc_link::<FragDesc>("mix->net", RING_CAP, LinkPolicy::Reliable)
        .expect("mix->net");

    let free_net_from_sink = net_rx_slab.add_return_ring("sink", 2048).expect("free net");
    let free_ack_from_sink = ack_slab.add_return_ring("sink", 512).expect("free ack");

    builder
        .add_tile(
            AckOutTile::new(
                PEERS[1].clone(),
                Arc::clone(&encoder),
                Arc::clone(&peers),
                ack_slab,
                Duration::from_millis(50),
                decode_to_ack_rxs,
                ack_to_mix_tx,
                Arc::clone(&stop),
            ),
            coop,
        )
        .expect("add ack_out");

    builder
        .add_tile(
            MixTile::new(
                &mixer_cfg,
                Some(ack_to_mix_rx),
                enc_to_mix_rxs,
                decode_to_mix_rxs,
                mix_to_net_tx,
                Arc::clone(&stop),
            ),
            coop,
        )
        .expect("add mix");

    builder
        .add_tile(
            FloodFeederTile {
                slab: net_rx_slab,
                to_decodes: decode_in_txs,
                flood_packets: Arc::new(relay_packets.to_vec()),
                sender_peer_idx: 0,
                cursor: 0,
                rr: 0,
                exhausted,
                stop: Arc::clone(&stop),
            },
            coop,
        )
        .expect("add feeder");

    builder
        .add_tile(
            RelaySinkTile {
                from_mix: mix_to_net_rx,
                free_by_owner: vec![(0, free_net_from_sink), (2, free_ack_from_sink)],
                relay_peer_idx: 2,
                target,
                seen: 0,
                lats: Arc::clone(&lats),
                done: Arc::clone(&done),
                done_ns: Arc::clone(&done_ns),
                stop: Arc::clone(&stop),
            },
            coop,
        )
        .expect("add relay sink");

    let topology = builder.build().expect("valid Bench A topology");
    let t0_ns = clock.now_ns();
    let runner = CooperativeRunner::start_with_clock(topology, CooperativeConfig::default(), Arc::clone(&clock))
        .expect("start Bench A runner");
    assert_eq!(runner.thread_count(), expected_threads);

    while !done.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let end_ns = done_ns.load(Ordering::Acquire);
    let rss_after = read_vm_rss_kib();
    runner.stop_and_join().expect("clean Bench A shutdown");

    let wall_s = (end_ns.saturating_sub(t0_ns) as f64) / 1_000_000_000.0;
    let mut lats = lats.lock().clone();
    lats.sort_unstable();

    BenchAStats {
        label,
        hops,
        mixer_mode,
        forwarded: lats.len() as u64,
        wall_ms: wall_s * 1_000.0,
        relay_pps: lats.len() as f64 / wall_s,
        p50_ms: percentile_ms(&lats, 0.50),
        p99_ms: percentile_ms(&lats, 0.99),
        p999_ms: percentile_ms(&lats, 0.999),
        rss_kib: rss_after,
        rss_delta_kib: rss_after as i64 - rss_before as i64,
    }
}

// ---------------------------------------------------------------------------
// Bench D: Pipeline E2E A/B (3-hop SURB + Ack Loopback + Multi-Encode Sharding)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BenchDStats {
    label: String,
    pix: &'static str,
    packets: usize,
    wall_ms: f64,
    e2e_pps: f64,
    wire_mibs: f64,
    acks_verified: u64,
    out_of_order: u64,
}

fn build_pix_for_pseudonyms(mode: PixMode, count: usize) -> (Arc<SsaShareGenerator<HoprPixSpec>>, Vec<HoprPseudonym>) {
    let pseudonyms: Vec<_> = (0..count).map(|_| HoprPseudonym::random()).collect();
    match mode {
        PixMode::Off => (
            Arc::new(SsaShareGenerator::new(SsaGeneratorConfig::default())),
            pseudonyms,
        ),
        PixMode::On => {
            let ssa_gen = SsaShareGenerator::new(SsaGeneratorConfig {
                threshold: DEFAULT_POLY_THRESHOLD,
                polynomials_per_ssa: MAX_POLYS_PER_SSA,
                ..Default::default()
            });
            for p in &pseudonyms {
                ssa_gen
                    .new_ssa_commitment(p, SsaIndex::MIN)
                    .expect("pix commitment must succeed");
            }
            (Arc::new(ssa_gen), pseudonyms)
        }
    }
}

fn run_bench_d_baseline(
    rt: &tokio::runtime::Runtime,
    ack_packets: &[(PeerId, Bytes)],
    pix: PixMode,
    total_packets: usize,
    pseudonym_count: usize,
) -> BenchDStats {
    hopr_utils::parallelize::cpu::with_arbitration(ArbitrationConfig::Enabled {
        occupancy_pct: 75,
        encode_reserve_pct: 50,
    });
    let (ssa_gen, pseudonyms) = build_pix_for_pseudonyms(pix, pseudonym_count);
    let chain_api = build_chain_api(0);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[0].clone(),
        Default::default(),
        Default::default(),
    );
    let encoder = HoprEncoder::new(
        PEERS_CHAIN[0].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    );
    let decoder = HoprDecoder::new(
        (PEERS[0].clone(), PEERS_CHAIN[0].clone()),
        chain_api.clone(),
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    );

    let fwd_path = make_path(rt, &chain_api, 0, &[1, 2, 3, 4]);
    let ret_path = make_path(rt, &chain_api, 4, &[3, 2, 1, 0]);
    let routings: Vec<_> = pseudonyms
        .iter()
        .map(|&pseudonym| ResolvedTransportRouting::Forward {
            pseudonym,
            forward_path: fwd_path.clone(),
            return_paths: vec![ret_path.clone()],
        })
        .collect();

    let (wall_s, emitted, acks_sent) = rt.block_on(async {
        let (wire_in_tx, wire_in_rx) = mpsc::channel::<(PeerId, Bytes)>(RING_CAP);
        let (api_send_tx, api_send_rx) =
            mpsc::channel::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>(RING_CAP);
        let (api_recv_tx, _api_recv_rx) = mpsc::channel::<(HoprPseudonym, ApplicationDataIn)>(64);
        let (ticket_events_tx, _ticket_events_rx) = mpsc::channel::<TicketEvent>(RING_CAP);

        let mixer_cfg = MixerConfig {
            capacity: RING_CAP,
            ..MixerConfig::new_poisson(Duration::ZERO, 0.01)
        };
        let (mixer_tx, mut mixer_rx) = hopr_transport_mixer::poisson_channel::<(PeerId, Bytes)>(mixer_cfg);

        let processes = PacketPipelineBuilder::new(PEERS[0].clone())
            .transport((mixer_tx, wire_in_rx))
            .codec((encoder, decoder))
            .api((api_recv_tx, api_send_rx))
            .with_ticket_processing(ticket_proc, ticket_events_tx)
            .build_for_relay();

        let ack_buf: Arc<Vec<(PeerId, Bytes)>> = Arc::new(ack_packets.to_vec());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<(Instant, usize, u64)>();

        let stub = {
            let mut ack_tx = wire_in_tx;
            let acks = Arc::clone(&ack_buf);
            tokio::spawn(async move {
                let mut seen = 0usize;
                let mut acks_pushed = 0u64;
                while let Some((_peer, _bytes)) = mixer_rx.next().await {
                    seen += 1;
                    let ack = acks[seen % acks.len()].clone();
                    if ack_tx.try_send(ack).is_ok() {
                        acks_pushed += 1;
                    }
                    if seen >= total_packets {
                        let _ = done_tx.send((Instant::now(), seen, acks_pushed));
                        break;
                    }
                }
            })
        };

        let t0 = Instant::now();
        let sender = {
            let mut tx = api_send_tx;
            let routings = routings.clone();
            tokio::spawn(async move {
                for i in 0..total_packets {
                    let p = i % pseudonym_count;
                    let seq = (i / pseudonym_count) as u64;
                    let mut body = vec![0u8; 300];
                    body[..8].copy_from_slice(&seq.to_le_bytes());
                    let app = ApplicationData::new(3000u64 + p as u64, body).expect("app");
                    if tx
                        .send((routings[p].clone(), ApplicationDataOut::with_no_packet_info(app)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };

        let (t_end, seen, acks_pushed) = done_rx.await.expect("all E2E packets must complete");
        let _ = sender.await;
        let _ = stub.await;
        processes.abort_all();
        (t_end.duration_since(t0).as_secs_f64(), seen, acks_pushed)
    });

    for p in &pseudonyms {
        assert_pix_budget_remaining(pix, &ssa_gen, p);
    }

    let wire_bytes = (emitted * HoprPacket::SIZE) as f64;
    BenchDStats {
        label: "Baseline Tokio+Rayon (2T + 2R = 4 thr)".to_owned(),
        pix: pix.as_str(),
        packets: emitted,
        wall_ms: wall_s * 1_000.0,
        e2e_pps: emitted as f64 / wall_s,
        wire_mibs: wire_bytes / (1024.0 * 1024.0) / wall_s,
        acks_verified: acks_sent,
        out_of_order: 0,
    }
}

struct E2eLoopbackSinkTile {
    from_mix: LinkRx<FragDesc>,
    free_by_owner: Vec<(u16, FreeTx)>,
    ack_slab: SlabOwner,
    to_decode: LinkTx<FragDesc>,
    ack_packets: Arc<Vec<(PeerId, Bytes)>>,
    expected_seq: Vec<u64>,
    ooo_count: Arc<AtomicU64>,
    target: usize,
    emitted: usize,
    done: Arc<AtomicBool>,
    done_ns: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Tile for E2eLoopbackSinkTile {
    fn name(&self) -> &str {
        "e2e_loopback"
    }

    fn attach_waker(&mut self, waker: &Arc<TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.ack_slab.reclaim();
        if self.stop.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_mix.drain_batch(&mut batch);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        let mut acks_pushed = 0u64;
        for desc in &batch[..n] {
            if let Some((_, ftx)) = self.free_by_owner.iter_mut().find(|(o, _)| *o == desc.slab_owner) {
                let _ = ftx.try_free(desc.slot_idx);
            }
            if desc.flags == FragKind::Final as u16 {
                let p = u32::from_le_bytes([desc.meta[0], desc.meta[1], desc.meta[2], desc.meta[3]]) as usize;
                let seq = u64::from_le_bytes([
                    desc.meta[4],
                    desc.meta[5],
                    desc.meta[6],
                    desc.meta[7],
                    desc.meta[8],
                    desc.meta[9],
                    desc.meta[10],
                    desc.meta[11],
                ]);
                if let Some(exp) = self.expected_seq.get_mut(p) {
                    if seq != *exp {
                        self.ooo_count.fetch_add(1, Ordering::Relaxed);
                    }
                    *exp = seq + 1;
                }
                self.emitted += 1;

                // Loop back one real encoded acknowledgement packet into DecodeTile -> TicketTile.
                if self.to_decode.available_credits() > 0
                    && let Some(slot_idx) = self.ack_slab.alloc()
                {
                    let ack_bytes = &self.ack_packets[self.emitted % self.ack_packets.len()].1;
                    if let Ok(mut slot) = self.ack_slab.try_slot_mut(slot_idx) {
                        slot[..ack_bytes.len()].copy_from_slice(ack_bytes);
                    }
                    let mut ack_desc = FragDesc::with_slot(
                        self.ack_slab.owner(),
                        slot_idx,
                        ack_bytes.len() as u16,
                        FragKind::RawWire,
                        now_ns,
                    );
                    ack_desc.peer_idx = 1;
                    if self.to_decode.try_push_no_wake(ack_desc).is_ok() {
                        acks_pushed += 1;
                    } else {
                        self.ack_slab.free_local(slot_idx);
                    }
                }

                if self.emitted >= self.target && !self.done.swap(true, Ordering::AcqRel) {
                    self.done_ns.store(now_ns, Ordering::Release);
                    self.stop.store(true, Ordering::Release);
                }
            }
        }
        if acks_pushed > 0 {
            self.to_decode.notify_consumers();
            metrics.frags_out.fetch_add(acks_pushed, Ordering::Relaxed);
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.ack_slab.reclaim();
    }
}

fn run_bench_d_tile(
    rt: &tokio::runtime::Runtime,
    ack_packets: &[(PeerId, Bytes)],
    pix: PixMode,
    encode_replicas: usize,
    total_packets: usize,
    pseudonym_count: usize,
) -> BenchDStats {
    let expected_threads = encode_replicas + 2; // M Encode + 1 Decode + 1 Coop (Mix + Ticket + Loopback)
    let label = format!("Tile (1D + {encode_replicas}E + 1C = {expected_threads} thr, M={encode_replicas})");
    let (ssa_gen, pseudonyms) = build_pix_for_pseudonyms(pix, pseudonym_count);
    let chain_api = build_chain_api(0);
    let surb_store = MemorySurbStore::new(SurbStoreConfig::default());
    let ticket_mgr = Arc::new(HoprTicketFactory::new(MemoryStore::default()));
    let ticket_proc = Arc::new(HoprUnacknowledgedTicketProcessor::new(
        chain_api.clone(),
        PEERS_CHAIN[0].clone(),
        Default::default(),
        Default::default(),
    ));
    let encoder = Arc::new(HoprEncoder::new(
        PEERS_CHAIN[0].clone(),
        chain_api.clone(),
        surb_store.clone(),
        ticket_mgr.clone(),
        Default::default(),
        Arc::clone(&ssa_gen),
        codec_config(),
    ));
    let decoder = Arc::new(HoprDecoder::new(
        (PEERS[0].clone(), PEERS_CHAIN[0].clone()),
        chain_api.clone(),
        surb_store,
        ticket_mgr,
        Default::default(),
        codec_config(),
        ticket_proc.unacked_value_ledger(),
    ));
    let peers = Arc::new(PeerTable::from_keys(PEERS.iter().map(|kp| *kp.public())));

    let fwd_path = make_path(rt, &chain_api, 0, &[1, 2, 3, 4]);
    let ret_path = make_path(rt, &chain_api, 4, &[3, 2, 1, 0]);
    let routings: Vec<_> = pseudonyms
        .iter()
        .map(|&pseudonym| ResolvedTransportRouting::Forward {
            pseudonym,
            forward_path: fwd_path.clone(),
            return_paths: vec![ret_path.clone()],
        })
        .collect();

    let clock = Arc::new(SystemClock::new());
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let done_ns = Arc::new(AtomicU64::new(0));
    let ooo_count = Arc::new(AtomicU64::new(0));

    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (mut ack_rx_slab, ack_rx_access) = builder.add_slab(SlabOwnerId(0), 1024).expect("ack rx slab");
    let free_ack_from_decode = ack_rx_slab.add_return_ring("decode0", 1024).expect("free ack rx");

    let mut app_txs = Vec::with_capacity(encode_replicas);
    let mut app_wakers = Vec::with_capacity(encode_replicas);
    let mut enc_to_mix_rxs = Vec::with_capacity(encode_replicas);
    let mut free_by_owner = Vec::with_capacity(encode_replicas);

    for j in 0..encode_replicas {
        let owner_id = (j + 1) as u16;
        let (mut enc_slab, _) = builder.add_slab(SlabOwnerId(owner_id), 1024).expect("enc slab");
        let free_from_sink = enc_slab.add_return_ring(&format!("sink{j}"), 1024).expect("free enc");
        free_by_owner.push((owner_id, free_from_sink));

        let (app_tx, app_rx) = crossfire::spsc::bounded_blocking::<EncodeRequest>(RING_CAP);
        let (enc_tx, enc_rx) = builder
            .add_spsc_link::<FragDesc>(&format!("encode{j}->mix"), RING_CAP, LinkPolicy::Reliable)
            .expect("enc->mix");
        let (enc_tile, enc_waker) = EncodeTile::new(
            format!("encode-{j}"),
            Arc::clone(&encoder),
            Arc::clone(&peers),
            enc_slab,
            app_rx,
            enc_tx,
            Arc::clone(&stop),
        );
        builder
            .add_tile(enc_tile, Placement::CooperativeGroup(j as u8))
            .expect("add encode");
        app_txs.push(app_tx);
        app_wakers.push(enc_waker);
        enc_to_mix_rxs.push(enc_rx);
    }

    let (ticket_tx, ticket_rx) = crossfire::spsc::bounded_blocking::<AckBatchMsg>(RING_CAP);
    let (ticket_tile, ticket_waker) = TicketTile::new(Arc::clone(&ticket_proc), vec![ticket_rx], Arc::clone(&stop));

    let (ack_to_dec_tx, ack_to_dec_rx) = builder
        .add_spsc_link::<FragDesc>("loopback->decode0", RING_CAP, LinkPolicy::DropNewest)
        .expect("loop->dec");
    let (dec_to_mix_tx, dec_to_mix_rx) = builder
        .add_spsc_link::<FragDesc>("decode0->mix", 64, LinkPolicy::Reliable)
        .expect("dec->mix");
    let (dec_to_ack_tx, _dec_to_ack_rx) = builder
        .add_spsc_link::<FragDesc>("decode0->ack_unused", 64, LinkPolicy::DropNewest)
        .expect("dec->ack");

    builder
        .add_tile(
            DecodeTile::new(
                "decode-0",
                Arc::clone(&decoder),
                Arc::clone(&ticket_proc),
                Arc::clone(&peers),
                ack_rx_access,
                ack_to_dec_rx,
                dec_to_mix_tx,
                dec_to_ack_tx,
                free_ack_from_decode,
                Arc::clone(&stop),
            )
            .with_ticket_sink(ticket_tx, ticket_waker),
            Placement::CooperativeGroup(encode_replicas as u8),
        )
        .expect("add decode");

    let coop = Placement::CooperativeGroup((encode_replicas + 1) as u8);
    let (mix_to_sink_tx, mix_to_sink_rx) = builder
        .add_spsc_link::<FragDesc>("mix->loopback", RING_CAP, LinkPolicy::Reliable)
        .expect("mix->sink");
    let mixer_cfg = MixerConfig {
        capacity: RING_CAP,
        ..MixerConfig::new_poisson(Duration::ZERO, 0.01)
    };
    builder
        .add_tile(
            MixTile::new(
                &mixer_cfg,
                None,
                enc_to_mix_rxs,
                vec![dec_to_mix_rx],
                mix_to_sink_tx,
                Arc::clone(&stop),
            ),
            coop,
        )
        .expect("add mix");
    builder.add_tile(ticket_tile, coop).expect("add ticket");
    builder
        .add_tile(
            E2eLoopbackSinkTile {
                from_mix: mix_to_sink_rx,
                free_by_owner,
                ack_slab: ack_rx_slab,
                to_decode: ack_to_dec_tx,
                ack_packets: Arc::new(ack_packets.to_vec()),
                expected_seq: vec![0u64; pseudonym_count],
                ooo_count: Arc::clone(&ooo_count),
                target: total_packets,
                emitted: 0,
                done: Arc::clone(&done),
                done_ns: Arc::clone(&done_ns),
                stop: Arc::clone(&stop),
            },
            coop,
        )
        .expect("add loopback sink");

    let topology = builder.build().expect("valid Bench D topology");
    let runner = CooperativeRunner::start_with_clock(topology, CooperativeConfig::default(), Arc::clone(&clock))
        .expect("start Bench D runner");
    assert_eq!(runner.thread_count(), expected_threads);
    let metrics = runner.metrics();

    let t0_ns = clock.now_ns();
    for i in 0..total_packets {
        let p = i % pseudonym_count;
        let seq = (i / pseudonym_count) as u64;
        let shard = p % encode_replicas;
        let mut body = vec![0u8; 300];
        body[..8].copy_from_slice(&seq.to_le_bytes());
        let app = ApplicationData::new(3000u64 + p as u64, body).expect("app");
        let mut meta = [0u8; 32];
        meta[0..4].copy_from_slice(&(p as u32).to_le_bytes());
        meta[4..12].copy_from_slice(&seq.to_le_bytes());
        let req = EncodeRequest {
            routing: routings[p].clone(),
            data: ApplicationDataOut::with_no_packet_info(app),
            enqueued_ns: clock.now_ns(),
            peer_override: None,
            meta,
        };
        app_txs[shard].send(req).expect("send encode req");
        if let Some(w) = app_wakers[shard].get() {
            w.wake_if_parked();
        }
    }

    while !done.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let end_ns = done_ns.load(Ordering::Acquire);
    let acks_verified = metrics.snapshot_of("ticket").map_or(0, |s| s.frags_out);
    runner.stop_and_join().expect("clean Bench D shutdown");

    for p in &pseudonyms {
        assert_pix_budget_remaining(pix, &ssa_gen, p);
    }

    let ooo = ooo_count.load(Ordering::Acquire);
    assert_eq!(
        ooo, 0,
        "{label}: per-pseudonym frame ordering broke across M={encode_replicas}"
    );

    let wall_s = (end_ns.saturating_sub(t0_ns) as f64) / 1_000_000_000.0;
    let wire_bytes = (total_packets * HoprPacket::SIZE) as f64;
    BenchDStats {
        label,
        pix: pix.as_str(),
        packets: total_packets,
        wall_ms: wall_s * 1_000.0,
        e2e_pps: total_packets as f64 / wall_s,
        wire_mibs: wire_bytes / (1024.0 * 1024.0) / wall_s,
        acks_verified,
        out_of_order: ooo,
    }
}

fn should_run_bench(letter: char) -> bool {
    let Ok(filter) = std::env::var("BENCH_FILTER") else {
        return true;
    };
    filter.is_empty() || filter.eq_ignore_ascii_case("all") || filter.to_ascii_uppercase().contains(letter)
}

fn main() {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let half = (cpus / 2).max(1);
    println!("=== Phase 2 Real-SPHINX Shootout (host vCPUs={cpus}, Baseline={half} Tokio + {half} Rayon) ===");

    // Initialize the production Rayon pool once (matching `hopr_lib::prepare_tokio_runtime`).
    hopr_utils::parallelize::cpu::init_thread_pool(half).expect("init rayon pool");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(half)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let run_a = should_run_bench('A');
    let run_b = should_run_bench('B');
    let run_c = should_run_bench('C');
    let run_d = should_run_bench('D');

    let relay_3hop_count = if run_b {
        8_000
    } else if run_a {
        4_000
    } else {
        1
    };
    println!(
        "\nPre-generating {relay_3hop_count} unique real 3-hop SPHINX packets ({} B each)...",
        HoprPacket::SIZE
    );
    let pregen_t0 = Instant::now();
    let flood_packets = pregenerate_relay_packets(&rt, &[1, 2, 3, 4], relay_3hop_count);
    println!(
        "Generated {} 3-hop packets in {:.2} s.",
        flood_packets.len(),
        pregen_t0.elapsed().as_secs_f64()
    );

    // -----------------------------------------------------------------------
    // Bench A: Pure Relay Forwarding A/B (1-hop & 3-hop, 0 ms & 50 ms Poisson)
    // -----------------------------------------------------------------------
    if run_a {
        const RELAY_N: usize = 4_000;
        let t1 = Instant::now();
        let relay_1hop = pregenerate_relay_packets(&rt, &[1, 2], RELAY_N);
        println!(
            "Generated {} 1-hop packets in {:.2} s.",
            relay_1hop.len(),
            t1.elapsed().as_secs_f64()
        );

        println!("\n--- Bench A: Pure Relay Forwarding ({RELAY_N} pkts, WIN_PROB={WIN_PROB}) ---");
        println!(
            "{:<42} | {:>4} | {:<12} | {:>7} | {:>9} | {:>7} | {:>7} | {:>8} | {:>9} | {:>8}",
            "Variant", "Hops", "Mixer", "Wall ms", "Relay p/s", "p50 ms", "p99 ms", "p99.9 ms", "VmRSS KiB", "dRSS KiB"
        );
        println!("{}", "-".repeat(138));

        for (hops, pkts) in [(1usize, &relay_1hop[..RELAY_N]), (3usize, &flood_packets[..RELAY_N])] {
            for poisson_50ms in [false, true] {
                let rows = [
                    run_bench_a_baseline(&rt, pkts, hops, poisson_50ms),
                    run_bench_a_tile(pkts, hops, poisson_50ms, 2, true),
                    run_bench_a_tile(pkts, hops, poisson_50ms, 3, false),
                ];
                for r in &rows {
                    assert_eq!(r.forwarded as usize, RELAY_N, "{} must forward all packets", r.label);
                    println!(
                        "{:<42} | {:>4} | {:<12} | {:>7.1} | {:>9.1} | {:>7.2} | {:>7.2} | {:>8.2} | {:>9} | {:>+8}",
                        r.label,
                        r.hops,
                        r.mixer_mode,
                        r.wall_ms,
                        r.relay_pps,
                        r.p50_ms,
                        r.p99_ms,
                        r.p999_ms,
                        r.rss_kib,
                        r.rss_delta_kib
                    );
                }
                println!("{}", "-".repeat(138));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Bench B1 & B2: #8246 Decode Flood vs SURB Encode (real SPHINX)
    // -----------------------------------------------------------------------
    if run_b {
        const SURB_BURST: usize = 200;
        for (title, pacing) in [
            (
                "Bench B1: #8246 Paced SURB (500 pps, 200 pkts) under 100% Decode Flood",
                Duration::from_millis(2),
            ),
            (
                "Bench B2: Unpaced 200-pkt SURB Burst under 100% Decode Flood",
                Duration::ZERO,
            ),
        ] {
            println!("\n--- {title} (WIN_PROB={WIN_PROB}) ---");
            println!(
                "{:<38} | {:<7} | {:>7} | {:>9} | {:>8} | {:>8} | {:>8} | {:>8} | {:>7} | {:>9}",
                "Variant", "PIX", "Wall ms", "SURB p/s", "p50 ms", "p95 ms", "p99 ms", "max ms", "Relays", "Relay p/s"
            );
            println!("{}", "-".repeat(130));

            for pix in [PixMode::Off, PixMode::On] {
                let rows = [
                    run_bench_b_baseline(
                        &rt,
                        &flood_packets,
                        pix,
                        ArbitrationConfig::Disabled,
                        SURB_BURST,
                        pacing,
                    ),
                    run_bench_b_baseline(
                        &rt,
                        &flood_packets,
                        pix,
                        ArbitrationConfig::Enabled {
                            occupancy_pct: 75,
                            encode_reserve_pct: 50,
                        },
                        SURB_BURST,
                        pacing,
                    ),
                    run_bench_b_tile(&rt, &flood_packets, pix, 1, SURB_BURST, pacing),
                    run_bench_b_tile(&rt, &flood_packets, pix, 2, SURB_BURST, pacing),
                ];
                for r in &rows {
                    assert_eq!(r.surb_count, SURB_BURST, "{} must complete full SURB burst", r.label);
                    assert!(r.relay_decoded > 0, "{} must decode real relay packets", r.label);
                    println!(
                        "{:<38} | {:<7} | {:>7.1} | {:>9.1} | {:>8.2} | {:>8.2} | {:>8.2} | {:>8.2} | {:>7} | {:>9.1}",
                        r.label,
                        r.pix,
                        r.surb_wall_ms,
                        r.surb_pps,
                        r.p50_ms,
                        r.p95_ms,
                        r.p99_ms,
                        r.max_ms,
                        r.relay_decoded,
                        r.relay_pps
                    );
                }
                println!("{}", "-".repeat(130));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Bench C: jura-dev Stalled Peer Egress Isolation (8 peers, Peer 7 stalled)
    // -----------------------------------------------------------------------
    if run_c {
        const PKTS_PER_PEER: usize = 200;
        println!(
            "\n--- Bench C: jura-dev Stalled Peer Egress (8 peers x {PKTS_PER_PEER} pkts, Peer 7 stalled, 20 ms Poisson) ---"
        );
        let c_prefix = run_bench_c_baseline(
            &rt,
            PKTS_PER_PEER,
            &flood_packets[0].1,
            EgressOverflowMode::BlockingTimeout(Duration::from_millis(15)),
        );
        let c_main = run_bench_c_baseline(
            &rt,
            PKTS_PER_PEER,
            &flood_packets[0].1,
            EgressOverflowMode::TrySendDropNewest,
        );
        let c_tile = run_bench_c_tile(PKTS_PER_PEER, &flood_packets[0].1);
        println!(
            "{:<58} | {:>10} | {:>9} | {:>8} | {:>8} | {:>8} | {:>7} | {:>9}",
            "Variant", "Delivered", "Wall ms", "Hlth p/s", "p50 ms", "p99 ms", "Drops", "Peak Q"
        );
        println!("{}", "-".repeat(136));
        for r in [&c_prefix, &c_main, &c_tile] {
            println!(
                "{:<58} | {:>4}/{:<5} | {:>9.1} | {:>8.1} | {:>8.2} | {:>8.2} | {:>7} | {:>9}",
                r.label,
                r.healthy_delivered,
                r.healthy_expected,
                r.wall_ms,
                r.healthy_pps,
                r.healthy_p50_ms,
                r.healthy_p99_ms,
                r.stalled_drops,
                r.peak_in_flight
            );
        }
    }

    // -----------------------------------------------------------------------
    // Bench D: Pipeline E2E A/B (3-hop SURB + Ack Loopback + M=2 Sharding)
    // -----------------------------------------------------------------------
    if run_d {
        const E2E_PACKETS: usize = 2_000;
        const PSEUDONYMS: usize = 4;
        let t_ack = Instant::now();
        let ack_packets = pregenerate_ack_packets(E2E_PACKETS);
        println!(
            "\nPre-generated {} real ack packets in {:.2} s.",
            ack_packets.len(),
            t_ack.elapsed().as_secs_f64()
        );
        println!(
            "\n--- Bench D: Pipeline E2E (3-hop SURB + Ack Loopback, {E2E_PACKETS} pkts across {PSEUDONYMS} pseudonyms, WIN_PROB={WIN_PROB}) ---"
        );
        println!(
            "{:<42} | {:<7} | {:>6} | {:>7} | {:>9} | {:>9} | {:>8} | {:>5}",
            "Variant", "PIX", "Pkts", "Wall ms", "E2E p/s", "Wire MiB/s", "Acks", "OOO"
        );
        println!("{}", "-".repeat(112));

        for pix in [PixMode::Off, PixMode::On] {
            let rows = [
                run_bench_d_baseline(&rt, &ack_packets, pix, E2E_PACKETS, PSEUDONYMS),
                run_bench_d_tile(&rt, &ack_packets, pix, 1, E2E_PACKETS, PSEUDONYMS),
                run_bench_d_tile(&rt, &ack_packets, pix, 2, E2E_PACKETS, PSEUDONYMS),
            ];
            for r in &rows {
                assert_eq!(r.packets, E2E_PACKETS, "{} must emit all E2E packets", r.label);
                assert_eq!(r.out_of_order, 0, "{} must preserve per-pseudonym order", r.label);
                println!(
                    "{:<42} | {:<7} | {:>6} | {:>7.1} | {:>9.1} | {:>9.2} | {:>8} | {:>5}",
                    r.label, r.pix, r.packets, r.wall_ms, r.e2e_pps, r.wire_mibs, r.acks_verified, r.out_of_order
                );
            }
            println!("{}", "-".repeat(112));
        }
    }
}
