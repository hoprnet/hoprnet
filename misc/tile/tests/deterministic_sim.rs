//! Phase 1 Gate 5b: Deterministic 10-minute virtual-clock simulation across 50,000 packets.

use std::{sync::atomic::Ordering, time::Instant};

use hopr_tile::{
    FragDesc, FragKind, FreeTx, HOPR_PACKET_SIZE, LinkPolicy, LinkRx, LinkTx, MemoryProfile, Placement, SimReport,
    SimRunner, SlabAccess, SlabOwner, SlabOwnerId, TickOutcome, Tile, TileMetrics, TopologyBuilder,
};

const TEN_MINUTES_NS: u64 = 600 * 1_000_000_000;
const TOTAL_PACKETS: u64 = 50_000;
const PACKET_INTERVAL_NS: u64 = TEN_MINUTES_NS / TOTAL_PACKETS; // 12 ms virtual spacing

/// Tiny deterministic xorshift64* PRNG so tests have zero external RNG dependencies.
struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

struct EntryNodeTile {
    slab: SlabOwner,
    to_relay: LinkTx<FragDesc>,
    sent: u64,
    next_send_ns: u64,
}

impl Tile for EntryNodeTile {
    fn name(&self) -> &str {
        "entry"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        self.slab.reclaim();
        if self.sent >= TOTAL_PACKETS {
            return TickOutcome::Shutdown;
        }
        if now_ns < self.next_send_ns {
            return TickOutcome::Idle {
                next_deadline_ns: Some(self.next_send_ns),
            };
        }

        let mut sent_now = 0u32;
        while self.sent < TOTAL_PACKETS && now_ns >= self.next_send_ns && sent_now < 16 {
            if self.to_relay.available_credits() == 0 {
                metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                break;
            }
            let Some(slot_idx) = self.slab.alloc() else {
                metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                break;
            };
            {
                let mut buf = self.slab.try_slot_mut(slot_idx).expect("fresh slot");
                buf[0..8].copy_from_slice(&self.sent.to_le_bytes());
            }
            let desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                HOPR_PACKET_SIZE as u16,
                FragKind::RawWire,
                now_ns,
            );
            self.to_relay.try_push_no_wake(desc).expect("credit verified");
            self.sent += 1;
            self.next_send_ns += PACKET_INTERVAL_NS;
            sent_now += 1;
        }
        if sent_now > 0 {
            self.to_relay.notify_consumers();
            metrics.frags_out.fetch_add(u64::from(sent_now), Ordering::Relaxed);
            TickOutcome::DidWork(sent_now)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: Some(self.next_send_ns),
            }
        }
    }

    fn shutdown(&mut self, _now_ns: u64) {
        self.slab.reclaim();
    }
}

/// Simulates a relay with seeded 0..200 ms mixing delay and a deterministic 30 s fault window.
struct RelayMixSimTile {
    slab: SlabAccess,
    from_entry: LinkRx<FragDesc>,
    to_exit: LinkTx<FragDesc>,
    free_entry: FreeTx,
    rng: XorShift64,
    pending: Vec<(u64, FragDesc)>,
    seen: u64,
}

impl Tile for RelayMixSimTile {
    fn name(&self) -> &str {
        "relay_mix"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut work = 0u32;
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_entry.drain_batch(&mut batch);

        // Simulated dead-relayer / stalled-link window between minute 4 and minute 4.5.
        let in_blackhole = (240_000_000_000..270_000_000_000).contains(&now_ns);

        for desc in &batch[..n] {
            self.seen += 1;
            if in_blackhole {
                self.free_entry.try_free(desc.slot_idx).expect("free ring");
                metrics.drops_backpressure.fetch_add(1, Ordering::Relaxed);
                work += 1;
                continue;
            }
            {
                let mut buf = self.slab.try_slot_mut(desc.slot_idx).expect("peel in place");
                buf[8] = 0xFE;
            }
            let delay_ms = self.rng.next_u64() % 200;
            let release_ns = now_ns + delay_ms * 1_000_000;
            let mut fwd = *desc;
            fwd.flags = FragKind::Forward as u16;
            self.pending.push((release_ns, fwd));
            work += 1;
        }
        if n > 0 {
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        }

        // Release every packet whose virtual mixing delay has elapsed.
        let mut next_due: Option<u64> = None;
        let mut idx = 0;
        let mut released = 0u64;
        while idx < self.pending.len() {
            let (due_ns, desc) = self.pending[idx];
            if due_ns <= now_ns {
                if self.to_exit.available_credits() == 0 {
                    metrics.credit_stalls.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                self.to_exit.try_push_no_wake(desc).expect("credit verified");
                self.pending.swap_remove(idx);
                released += 1;
                work += 1;
            } else {
                next_due = Some(next_due.map_or(due_ns, |cur| cur.min(due_ns)));
                idx += 1;
            }
        }
        if released > 0 {
            self.to_exit.notify_consumers();
            metrics.frags_out.fetch_add(released, Ordering::Relaxed);
        }

        if self.seen >= TOTAL_PACKETS && self.pending.is_empty() {
            TickOutcome::Shutdown
        } else if work > 0 {
            TickOutcome::DidWork(work)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: next_due,
            }
        }
    }
}

struct ExitNodeTile {
    slab: SlabAccess,
    from_relay: LinkRx<FragDesc>,
    free_entry: FreeTx,
}

impl Tile for ExitNodeTile {
    fn name(&self) -> &str {
        "exit"
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut batch = [FragDesc::default(); 32];
        let n = self.from_relay.drain_batch(&mut batch);
        if n == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        for desc in &batch[..n] {
            {
                let slot = self.slab.try_slot_ref(desc.slot_idx).expect("exit reads slot");
                assert_eq!(slot[8], 0xFE, "relay must have peeled slot");
            }
            self.free_entry.try_free(desc.slot_idx).expect("free ring");
        }
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        TickOutcome::DidWork(n as u32)
    }
}

fn run_ten_minute_sim(seed: u64) -> (SimReport, usize) {
    let mut builder = TopologyBuilder::new(MemoryProfile::Edge);
    let (mut entry_slab, slab_access) = builder.add_slab(SlabOwnerId(0), 512).expect("entry slab");
    let free_relay = entry_slab.add_return_ring("relay", 512).expect("relay free ring");
    let free_exit = entry_slab.add_return_ring("exit", 512).expect("exit free ring");

    let (e2r_tx, e2r_rx) = builder
        .add_spsc_link::<FragDesc>("entry->relay", 256, LinkPolicy::Reliable)
        .expect("e2r");
    let (r2x_tx, r2x_rx) = builder
        .add_spsc_link::<FragDesc>("relay->exit", 256, LinkPolicy::Reliable)
        .expect("r2x");

    builder
        .add_tile(
            EntryNodeTile {
                slab: entry_slab,
                to_relay: e2r_tx,
                sent: 0,
                next_send_ns: 0,
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add entry");
    builder
        .add_tile(
            RelayMixSimTile {
                slab: slab_access.clone(),
                from_entry: e2r_rx,
                to_exit: r2x_tx,
                free_entry: free_relay,
                rng: XorShift64(seed),
                pending: Vec::with_capacity(256),
                seen: 0,
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add relay");
    builder
        .add_tile(
            ExitNodeTile {
                slab: slab_access.clone(),
                from_relay: r2x_rx,
                free_entry: free_exit,
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add exit");

    let topology = builder.build().expect("valid topology");
    let mut sim = SimRunner::new(topology, 0);
    // Run to 10 minutes + 1 second drain buffer so last 200 ms delayed packets exit cleanly.
    let report = sim.run_until(TEN_MINUTES_NS + 1_000_000_000);
    (report, slab_access.in_use())
}

#[test]
fn gate5b_ten_minute_50k_packet_sim_is_fast_and_bit_identical() {
    let start = Instant::now();
    let (run1, leaked1) = run_ten_minute_sim(0xDEAD_BEEF_CAFE_BABE);
    let wall = start.elapsed();

    let (run2, leaked2) = run_ten_minute_sim(0xDEAD_BEEF_CAFE_BABE);
    let (run_diff_seed, leaked3) = run_ten_minute_sim(0x1234_5678_9ABC_DEF0);

    assert!(
        wall < std::time::Duration::from_secs(1),
        "10-minute virtual sim took {wall:?} (must finish in <1 s wall time)"
    );
    assert_eq!(run1, run2, "same seed must yield bit-for-bit identical SimReport");
    assert_ne!(
        run1.telemetry_hash, run_diff_seed.telemetry_hash,
        "different seed must yield a distinct telemetry hash"
    );
    assert_eq!(leaked1, 0);
    assert_eq!(leaked2, 0);
    assert_eq!(leaked3, 0);

    let entry_out = run1
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "entry")
        .expect("entry")
        .1
        .frags_out;
    let relay_drops = run1
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "relay_mix")
        .expect("relay")
        .1
        .drops_backpressure;
    let exit_in = run1
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "exit")
        .expect("exit")
        .1
        .frags_in;

    assert_eq!(entry_out, TOTAL_PACKETS);
    assert!(relay_drops > 2_000, "30 s blackhole must drop ~2,500 packets");
    assert_eq!(exit_in + relay_drops, TOTAL_PACKETS);
}
