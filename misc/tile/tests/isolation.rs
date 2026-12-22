//! Phase 1 Gates 3, 4, and 5a: #8246 decode-vs-encode isolation, stalled-peer OOM isolation,
//! and CooperativeRunner idle CPU + fast wake verification.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use hopr_tile::{
    CooperativeConfig, CooperativeRunner, FragDesc, FragKind, FreeTx, HOPR_PACKET_SIZE, LinkPolicy, LinkRx, LinkTx,
    MemoryProfile, Placement, PushError, SimRunner, SlabAccess, SlabOwner, SlabOwnerId, SpinPolicy, SystemClock,
    ThreadedConfig, ThreadedRunner, TickOutcome, Tile, TileMetrics, TopologyBuilder,
};

// ---------------------------------------------------------------------------
// Gate 3: Synthetic #8246 proof — saturated decode never starves encode
// ---------------------------------------------------------------------------

struct SaturatedDecodeTile {
    started: Arc<AtomicBool>,
    stop_flood: Arc<AtomicBool>,
    crypto_iters: u64,
    ticks_done: u64,
}

impl Tile for SaturatedDecodeTile {
    fn name(&self) -> &str {
        "decode_flood"
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if self.stop_flood.load(Ordering::Relaxed) {
            return TickOutcome::Shutdown;
        }
        // Burn CPU on a tight hash-like loop simulating 100% saturated SPHINX decode load.
        let mut acc = self.crypto_iters.wrapping_add(1);
        for _ in 0..40_000 {
            acc = acc.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        }
        std::hint::black_box(acc);
        self.crypto_iters = acc;
        self.ticks_done += 1;
        if self.ticks_done >= 5 {
            self.started.store(true, Ordering::Release);
        }
        metrics.frags_in.fetch_add(1, Ordering::Relaxed);
        TickOutcome::DidWork(1)
    }
}

struct SurbEncodeTile {
    flood_started: Arc<AtomicBool>,
    to_mix: LinkTx<FragDesc>,
    target: u64,
    sent: u64,
}

impl Tile for SurbEncodeTile {
    fn name(&self) -> &str {
        "encode_surb"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if !self.flood_started.load(Ordering::Acquire) {
            return TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 500_000),
            };
        }
        if self.sent >= self.target {
            return TickOutcome::Shutdown;
        }
        let mut pushed = 0u32;
        while self.sent < self.target && pushed < 16 {
            let desc = FragDesc::inline(FragKind::Final, now_ns, 0, [0x42; 32]);
            match self.to_mix.try_push_no_wake(desc) {
                Ok(_) => {
                    self.sent += 1;
                    pushed += 1;
                }
                Err(PushError::Full(_)) => {
                    metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                Err(PushError::Dropped) => unreachable!("reliable ring"),
            }
        }
        if pushed > 0 {
            self.to_mix.notify_consumers();
            metrics.frags_out.fetch_add(u64::from(pushed), Ordering::Relaxed);
            TickOutcome::DidWork(pushed)
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

struct MixLatencyCollector {
    from_encode: LinkRx<FragDesc>,
    target: u64,
    received: u64,
    max_latency_ns: Arc<AtomicU64>,
    stop_flood: Arc<AtomicBool>,
}

impl Tile for MixLatencyCollector {
    fn name(&self) -> &str {
        "mix_collector"
    }

    fn attach_waker(&mut self, waker: &Arc<hopr_tile::TileWaker>) {
        self.from_encode.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_encode.drain_batch(&mut batch);
        if n > 0 {
            for desc in &batch[..n] {
                let lat = now_ns.saturating_sub(desc.ts_ns);
                self.max_latency_ns.fetch_max(lat, Ordering::Relaxed);
            }
            self.received += n as u64;
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
            if self.received >= self.target {
                self.stop_flood.store(true, Ordering::Release);
                return TickOutcome::Shutdown;
            }
            return TickOutcome::DidWork(n as u32);
        }
        if self.received >= self.target {
            self.stop_flood.store(true, Ordering::Release);
            TickOutcome::Shutdown
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

#[test]
fn gate3_saturated_decode_does_not_starve_encode() {
    const SURB_BURST: u64 = 5_000;
    let flood_started = Arc::new(AtomicBool::new(false));
    let stop_flood = Arc::new(AtomicBool::new(false));
    let max_latency_ns = Arc::new(AtomicU64::new(0));

    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (enc_tx, enc_rx) = builder
        .add_spsc_link::<FragDesc>("encode->mix", 256, LinkPolicy::Reliable)
        .expect("encode link");

    builder
        .add_tile(
            SaturatedDecodeTile {
                started: Arc::clone(&flood_started),
                stop_flood: Arc::clone(&stop_flood),
                crypto_iters: 0,
                ticks_done: 0,
            },
            Placement::Dedicated { core: None },
        )
        .expect("add decode_flood");

    builder
        .add_tile(
            SurbEncodeTile {
                flood_started: Arc::clone(&flood_started),
                to_mix: enc_tx,
                target: SURB_BURST,
                sent: 0,
            },
            Placement::Dedicated { core: None },
        )
        .expect("add encode");

    let mix_waker = builder
        .add_tile(
            MixLatencyCollector {
                from_encode: enc_rx,
                target: SURB_BURST,
                received: 0,
                max_latency_ns: Arc::clone(&max_latency_ns),
                stop_flood: Arc::clone(&stop_flood),
            },
            Placement::Dedicated { core: None },
        )
        .expect("add mix");
    let _ = mix_waker;

    let topology = builder.build().expect("valid topology");
    let start = Instant::now();
    let runner = ThreadedRunner::start(
        topology,
        ThreadedConfig {
            spin_policy: SpinPolicy::Adaptive {
                budget: Duration::from_micros(50),
            },
            ..Default::default()
        },
    )
    .expect("start threaded runner");

    let metrics = runner.metrics();
    runner.join().expect("clean thread exit");
    let elapsed = start.elapsed();

    let decode_ticks = metrics.snapshot_of("decode_flood").expect("decode snap").work_ticks;
    let enc_out = metrics.snapshot_of("encode_surb").expect("encode snap").frags_out;
    let mix_in = metrics.snapshot_of("mix_collector").expect("mix snap").frags_in;
    let worst_ms = max_latency_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;

    assert!(decode_ticks > 0, "decode flood must actually run concurrently");
    assert_eq!(enc_out, SURB_BURST);
    assert_eq!(mix_in, SURB_BURST);
    assert!(
        elapsed < Duration::from_secs(2),
        "encode was starved under decode flood: elapsed {elapsed:?}, worst_ms={worst_ms:.2}"
    );
}

// ---------------------------------------------------------------------------
// Gate 4: Synthetic jura-dev proof — stalled peer drops cleanly, zero HOL, fixed RAM
// ---------------------------------------------------------------------------

struct OriginatorTile {
    slab: SlabOwner,
    to_net: LinkTx<FragDesc>,
    per_peer: u64,
    sent: u64,
}

impl Tile for OriginatorTile {
    fn name(&self) -> &str {
        "encode"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let total = self.per_peer * 2;
        if self.sent >= total {
            self.slab.reclaim();
            return TickOutcome::Shutdown;
        }
        let mut pushed = 0u32;
        while self.sent < total && pushed < 16 {
            if self.to_net.available_credits() == 0 {
                break;
            }
            let Some(slot_idx) = self.slab.alloc() else {
                metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                break;
            };
            {
                let mut buf = self.slab.try_slot_mut(slot_idx).expect("fresh slot");
                buf[0] = (self.sent & 0xFF) as u8;
            }
            let mut desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                HOPR_PACKET_SIZE as u16,
                FragKind::Forward,
                now_ns,
            );
            // Alternate healthy peer (0) and stalled peer (1).
            desc.peer_idx = (self.sent % 2) as u32;
            self.to_net.try_push_no_wake(desc).expect("credit checked");
            self.sent += 1;
            pushed += 1;
        }
        if pushed > 0 {
            self.to_net.notify_consumers();
            metrics.frags_out.fetch_add(u64::from(pushed), Ordering::Relaxed);
            TickOutcome::DidWork(pushed)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 1_000_000),
            }
        }
    }
}

struct PerPeerNetEgressTile {
    from_mix: LinkRx<FragDesc>,
    peer0_tx: LinkTx<FragDesc>,
    peer1_stalled_tx: LinkTx<FragDesc>,
    free_encode: FreeTx,
    expected_total: u64,
    seen: u64,
    peak_in_use: Arc<AtomicU64>,
    slab_access: SlabAccess,
}

impl Tile for PerPeerNetEgressTile {
    fn name(&self) -> &str {
        "net_egress"
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_mix.drain_batch(&mut batch);
        if n == 0 {
            return if self.seen >= self.expected_total {
                TickOutcome::Shutdown
            } else {
                TickOutcome::Idle { next_deadline_ns: None }
            };
        }

        self.peak_in_use
            .fetch_max(self.slab_access.in_use() as u64, Ordering::Relaxed);

        for desc in &batch[..n] {
            self.seen += 1;
            if desc.peer_idx == 0 {
                // Healthy peer: forward into peer 0's independent egress ring.
                self.peer0_tx.try_push_no_wake(*desc).expect("peer 0 drains promptly");
                metrics.frags_out.fetch_add(1, Ordering::Relaxed);
            } else {
                // Stalled peer: per-peer DropNewest ring discards once full and frees the slot
                // immediately so slab memory stays strictly bounded.
                match self.peer1_stalled_tx.try_push_no_wake(*desc) {
                    Ok(_) => {
                        metrics.frags_out.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(PushError::Dropped) => {
                        self.free_encode
                            .try_free(desc.slot_idx)
                            .expect("free ring sized to slab");
                        metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(PushError::Full(_)) => unreachable!("stalled peer ring uses DropNewest"),
                }
            }
        }
        self.peer0_tx.notify_consumers();
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);

        if self.seen >= self.expected_total {
            TickOutcome::Shutdown
        } else {
            TickOutcome::DidWork(n as u32)
        }
    }
}

struct HealthyPeerDrainTile {
    rx: LinkRx<FragDesc>,
    free_encode: FreeTx,
    expected: u64,
    delivered: u64,
}

impl Tile for HealthyPeerDrainTile {
    fn name(&self) -> &str {
        "peer0_healthy"
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut batch = [FragDesc::default(); 32];
        let n = self.rx.drain_batch(&mut batch);
        if n > 0 {
            for desc in &batch[..n] {
                self.free_encode
                    .try_free(desc.slot_idx)
                    .expect("free ring sized to slab");
            }
            self.delivered += n as u64;
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
            return if self.delivered >= self.expected {
                TickOutcome::Shutdown
            } else {
                TickOutcome::DidWork(n as u32)
            };
        }
        if self.delivered >= self.expected {
            TickOutcome::Shutdown
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

#[test]
fn gate4_stalled_peer_drops_without_hol_blocking_or_oom() {
    const PER_PEER: u64 = 1_000;
    const SLAB_SLOTS: usize = 128;

    let mut builder = TopologyBuilder::new(MemoryProfile::Edge);
    let (mut encode_slab, slab_access) = builder.add_slab(SlabOwnerId(1), SLAB_SLOTS).expect("slab");
    let free_from_egress = encode_slab
        .add_return_ring("net_egress", SLAB_SLOTS)
        .expect("free ring 1");
    let free_from_peer0 = encode_slab.add_return_ring("peer0", SLAB_SLOTS).expect("free ring 2");

    let (mix_tx, mix_rx) = builder
        .add_spsc_link::<FragDesc>("encode->net", 64, LinkPolicy::Reliable)
        .expect("mix link");
    let (p0_tx, p0_rx) = builder
        .add_spsc_link::<FragDesc>("net->peer0", 64, LinkPolicy::Reliable)
        .expect("peer 0 link");
    // Peer 1 never drains — simulates a remote QUIC peer that stopped reading.
    let (p1_tx, _p1_stalled_rx) = builder
        .add_spsc_link::<FragDesc>("net->peer1_stalled", 16, LinkPolicy::DropNewest)
        .expect("peer 1 link");

    let peak_in_use = Arc::new(AtomicU64::new(0));

    builder
        .add_tile(
            OriginatorTile {
                slab: encode_slab,
                to_net: mix_tx,
                per_peer: PER_PEER,
                sent: 0,
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add encode");
    builder
        .add_tile(
            PerPeerNetEgressTile {
                from_mix: mix_rx,
                peer0_tx: p0_tx,
                peer1_stalled_tx: p1_tx,
                free_encode: free_from_egress,
                expected_total: PER_PEER * 2,
                seen: 0,
                peak_in_use: Arc::clone(&peak_in_use),
                slab_access: slab_access.clone(),
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add egress");
    builder
        .add_tile(
            HealthyPeerDrainTile {
                rx: p0_rx,
                free_encode: free_from_peer0,
                expected: PER_PEER,
                delivered: 0,
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add peer0");

    let topology = builder.build().expect("valid topology");
    assert!(
        topology.summary().allocated_bytes <= MemoryProfile::Edge.budget_bytes(),
        "must fit Edge memory ceiling"
    );

    let mut sim = SimRunner::new(topology, 0);
    let report = sim.run_until(10_000_000_000);

    let peer0_in = report
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "peer0_healthy")
        .expect("peer0 metrics")
        .1
        .frags_in;
    let egress_drops = report
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "net_egress")
        .expect("egress metrics")
        .1
        .drops_backpressure;

    assert_eq!(
        peer0_in, PER_PEER,
        "healthy peer 0 must receive 100% of packets with zero head-of-line blocking"
    );
    assert_eq!(
        egress_drops,
        PER_PEER - 16,
        "stalled peer 1 must drop all packets past its 16-slot ring"
    );
    assert!(
        peak_in_use.load(Ordering::Relaxed) <= SLAB_SLOTS as u64,
        "slab memory must never exceed fixed boot capacity"
    );
}

// ---------------------------------------------------------------------------
// Gate 5a: CooperativeRunner idles at ~0 CPU and wakes fast on external push
// ---------------------------------------------------------------------------

struct CoopEchoTile {
    rx: LinkRx<FragDesc>,
    wake_latency_ns: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
}

impl Tile for CoopEchoTile {
    fn name(&self) -> &str {
        "coop_echo"
    }

    fn attach_waker(&mut self, waker: &Arc<hopr_tile::TileWaker>) {
        self.rx.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        if let Some(desc) = self.rx.try_pop() {
            let lat = now_ns.saturating_sub(desc.ts_ns);
            self.wake_latency_ns.store(lat, Ordering::Release);
            metrics.frags_in.fetch_add(1, Ordering::Relaxed);
            self.done.store(true, Ordering::Release);
            return TickOutcome::DidWork(1);
        }
        TickOutcome::Idle { next_deadline_ns: None }
    }
}

#[test]
fn gate5a_cooperative_runner_parks_idle_and_wakes_promptly() {
    use hopr_tile::Clock as _;

    let clock = Arc::new(SystemClock::new());
    let wake_latency_ns = Arc::new(AtomicU64::new(u64::MAX));
    let done = Arc::new(AtomicBool::new(false));

    let mut builder = TopologyBuilder::new(MemoryProfile::Edge);
    let (mut external_tx, rx) = builder
        .add_spsc_link::<FragDesc>("edge->coop", 16, LinkPolicy::Reliable)
        .expect("coop ring");

    builder
        .add_tile(
            CoopEchoTile {
                rx,
                wake_latency_ns: Arc::clone(&wake_latency_ns),
                done: Arc::clone(&done),
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add coop tile");

    let topology = builder.build().expect("valid topology");
    let runner = CooperativeRunner::start_with_clock(
        topology,
        CooperativeConfig {
            housekeeping_interval: Duration::from_secs(60),
        },
        Arc::clone(&clock),
    )
    .expect("start cooperative runner");

    assert_eq!(runner.thread_count(), 1);
    let metrics = runner.metrics();

    // Sleep 120 ms while completely idle — tick count must stay near zero (no busy spin!).
    std::thread::sleep(Duration::from_millis(120));
    let idle_ticks = metrics.snapshot_of("coop_echo").expect("snap").ticks_total;
    assert!(
        idle_ticks <= 10,
        "cooperative runner must park on idle instead of spinning; observed {idle_ticks} ticks in 120 ms"
    );

    // Push a descriptor from outside the cooperative thread and verify immediate unpark.
    external_tx
        .try_push(FragDesc::inline(FragKind::Final, clock.now_ns(), 0, [1; 32]))
        .expect("push to parked coop tile");

    let wait_start = Instant::now();
    while !done.load(Ordering::Acquire) {
        assert!(
            wait_start.elapsed() < Duration::from_millis(200),
            "parked cooperative tile did not wake on incoming ring push"
        );
        std::thread::yield_now();
    }

    let wake_us = wake_latency_ns.load(Ordering::Acquire) / 1_000;
    assert!(
        wake_us < 5_000,
        "expected fast wake latency (<5 ms, typically <1 ms), observed {wake_us} us"
    );

    runner.stop_and_join().expect("clean shutdown");
}
