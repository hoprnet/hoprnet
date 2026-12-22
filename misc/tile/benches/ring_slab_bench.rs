//! Phase 1 Gate 2: Criterion throughput benchmark across a 4-tile ThreadedRunner relay chain.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use hopr_tile::{
    FragDesc, FragKind, HOPR_PACKET_SIZE, LinkPolicy, LinkRx, LinkTx, MemoryProfile, Placement, SlabAccess, SlabOwner,
    SlabOwnerId, SpinPolicy, ThreadedConfig, ThreadedRunner, TickOutcome, Tile, TileMetrics, TopologyBuilder,
};

const BATCH: usize = 64;
const PACKETS_PER_ITER: u64 = 100_000;

struct BenchNetTile {
    slab: SlabOwner,
    to_decode: LinkTx<FragDesc>,
    from_mix: LinkRx<FragDesc>,
    sent: u64,
    received: u64,
    target: u64,
    buf: [FragDesc; BATCH],
}

impl Tile for BenchNetTile {
    fn name(&self) -> &str {
        "net"
    }

    fn attach_waker(&mut self, waker: &Arc<hopr_tile::TileWaker>) {
        self.from_mix.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut work = 0u32;
        let n = self.from_mix.drain_batch(&mut self.buf);
        for desc in &self.buf[..n] {
            self.slab.free_local(desc.slot_idx);
            self.received += 1;
            work += 1;
        }
        if n > 0 {
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        }

        let mut pushed = 0u64;
        while self.sent < self.target && pushed < BATCH as u64 {
            if self.to_decode.available_credits() == 0 {
                break;
            }
            let Some(slot_idx) = self.slab.alloc() else {
                break;
            };
            {
                let mut slot = self.slab.try_slot_mut(slot_idx).expect("fresh slot");
                slot[0] = 0xAA;
            }
            let desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                HOPR_PACKET_SIZE as u16,
                FragKind::RawWire,
                now_ns,
            );
            self.to_decode.try_push_no_wake(desc).expect("credit checked");
            self.sent += 1;
            pushed += 1;
            work += 1;
        }
        if pushed > 0 {
            self.to_decode.notify_consumers();
            metrics.frags_out.fetch_add(pushed, Ordering::Relaxed);
        }

        if self.received >= self.target {
            TickOutcome::Shutdown
        } else if work > 0 {
            TickOutcome::DidWork(work)
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

struct BenchPassTile {
    name: &'static str,
    slab: Option<SlabAccess>,
    rx: LinkRx<FragDesc>,
    tx: LinkTx<FragDesc>,
    seen: u64,
    target: u64,
    buf: [FragDesc; BATCH],
}

impl Tile for BenchPassTile {
    fn name(&self) -> &str {
        self.name
    }

    fn attach_waker(&mut self, waker: &Arc<hopr_tile::TileWaker>) {
        self.rx.attach_waker(Arc::clone(waker));
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let cap = self.tx.available_credits().min(BATCH);
        if cap == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        let n = self.rx.drain_batch(&mut self.buf[..cap]);
        if n == 0 {
            return if self.seen >= self.target {
                TickOutcome::Shutdown
            } else {
                TickOutcome::Idle { next_deadline_ns: None }
            };
        }
        for desc in &self.buf[..n] {
            if let Some(ref slab) = self.slab {
                let mut slot = slab.try_slot_mut(desc.slot_idx).expect("exclusive slot");
                slot[0] ^= 0xFF;
            }
            self.tx.try_push_no_wake(*desc).expect("credit checked");
            self.seen += 1;
        }
        self.tx.notify_consumers();
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        metrics.frags_out.fetch_add(n as u64, Ordering::Relaxed);
        if self.seen >= self.target {
            TickOutcome::Shutdown
        } else {
            TickOutcome::DidWork(n as u32)
        }
    }
}

fn run_chain(packets: u64) {
    let mut builder = TopologyBuilder::new(MemoryProfile::Relay);
    let (net_slab, slab_access) = builder.add_slab(SlabOwnerId(0), 2048).expect("slab");
    let (a_tx, a_rx) = builder
        .add_spsc_link::<FragDesc>("net->decode", 1024, LinkPolicy::Reliable)
        .expect("a");
    let (b_tx, b_rx) = builder
        .add_spsc_link::<FragDesc>("decode->verify", 1024, LinkPolicy::Reliable)
        .expect("b");
    let (c_tx, c_rx) = builder
        .add_spsc_link::<FragDesc>("verify->mix", 1024, LinkPolicy::Reliable)
        .expect("c");
    let (d_tx, d_rx) = builder
        .add_spsc_link::<FragDesc>("mix->net", 1024, LinkPolicy::Reliable)
        .expect("d");

    builder
        .add_tile(
            BenchNetTile {
                slab: net_slab,
                to_decode: a_tx,
                from_mix: d_rx,
                sent: 0,
                received: 0,
                target: packets,
                buf: [FragDesc::default(); BATCH],
            },
            Placement::Dedicated { core: None },
        )
        .expect("net");
    builder
        .add_tile(
            BenchPassTile {
                name: "decode",
                slab: Some(slab_access),
                rx: a_rx,
                tx: b_tx,
                seen: 0,
                target: packets,
                buf: [FragDesc::default(); BATCH],
            },
            Placement::Dedicated { core: None },
        )
        .expect("decode");
    builder
        .add_tile(
            BenchPassTile {
                name: "verify",
                slab: None,
                rx: b_rx,
                tx: c_tx,
                seen: 0,
                target: packets,
                buf: [FragDesc::default(); BATCH],
            },
            Placement::Dedicated { core: None },
        )
        .expect("verify");
    builder
        .add_tile(
            BenchPassTile {
                name: "mix",
                slab: None,
                rx: c_rx,
                tx: d_tx,
                seen: 0,
                target: packets,
                buf: [FragDesc::default(); BATCH],
            },
            Placement::Dedicated { core: None },
        )
        .expect("mix");

    let topology = builder.build().expect("valid");
    let runner = ThreadedRunner::start(
        topology,
        ThreadedConfig {
            spin_policy: SpinPolicy::Adaptive {
                budget: Duration::from_micros(50),
            },
            ..Default::default()
        },
    )
    .expect("start");
    runner.join().expect("join");
}

fn bench_ring_slab_chain(c: &mut Criterion) {
    let mut group = c.benchmark_group("hopr_tile_relay_chain");
    group.throughput(Throughput::Elements(PACKETS_PER_ITER));
    group.sample_size(20);
    group.bench_function("4_tile_threaded_zero_copy_100k", |b| {
        b.iter(|| run_chain(PACKETS_PER_ITER));
    });
    group.finish();
}

criterion_group!(benches, bench_ring_slab_chain);
criterion_main!(benches);
