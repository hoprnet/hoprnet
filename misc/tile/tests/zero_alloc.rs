//! Phase 1 Gate 1: prove zero heap allocations on the 100,000-packet relay hot path.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use hopr_tile::{
    FragDesc, FragKind, HOPR_PACKET_SIZE, LinkPolicy, LinkRx, LinkTx, MemoryProfile, Placement, SimRunner, SlabAccess,
    SlabOwner, SlabOwnerId, TickOutcome, Tile, TileMetrics, TopologyBuilder,
};

struct CountingAlloc;

static RECORDING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `std::alloc::System` and updates one relaxed atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if RECORDING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Caller upholds `GlobalAlloc::alloc` layout invariants.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` invariants.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

const TARGET_PACKETS: u64 = 100_000;
const BATCH_SIZE: usize = 64;

struct NetRelayStub {
    slab: SlabOwner,
    to_decode: LinkTx<FragDesc>,
    from_mix: LinkRx<FragDesc>,
    sent: u64,
    completed: u64,
    rx_batch: [FragDesc; BATCH_SIZE],
}

impl Tile for NetRelayStub {
    fn name(&self) -> &str {
        "net"
    }

    fn init(&mut self, _now_ns: u64) {
        ALLOC_COUNT.store(0, Ordering::SeqCst);
        RECORDING.store(true, Ordering::SeqCst);
    }

    fn shutdown(&mut self, _now_ns: u64) {
        RECORDING.store(false, Ordering::SeqCst);
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut work = 0u32;

        // Drain egress frames from mix, verify in-place peel marker, and return slot locally.
        let n = self.from_mix.drain_batch(&mut self.rx_batch);
        for desc in &self.rx_batch[..n] {
            let slot = self
                .slab
                .try_slot_ref(desc.slot_idx)
                .expect("egress slot must be readable");
            assert_eq!(slot[0], 0xEE, "decode must have peeled packet in place");
            drop(slot);
            self.slab.free_local(desc.slot_idx);
            self.completed += 1;
            work += 1;
        }
        if n > 0 {
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        }

        // Inject next batch of inbound wire packets into pre-allocated slab slots.
        let mut pushed = 0u64;
        while self.sent < TARGET_PACKETS && pushed < BATCH_SIZE as u64 {
            if self.to_decode.available_credits() == 0 {
                break;
            }
            let Some(slot_idx) = self.slab.alloc() else {
                break;
            };
            {
                let mut buf = self.slab.try_slot_mut(slot_idx).expect("fresh slot must be idle");
                buf[0] = 0xAA;
                buf[HOPR_PACKET_SIZE - 1] = (self.sent & 0xFF) as u8;
            }
            let desc = FragDesc::with_slot(
                self.slab.owner(),
                slot_idx,
                HOPR_PACKET_SIZE as u16,
                FragKind::RawWire,
                now_ns,
            );
            self.to_decode
                .try_push_no_wake(desc)
                .expect("credit was verified before push");
            self.sent += 1;
            pushed += 1;
            work += 1;
        }
        if pushed > 0 {
            self.to_decode.notify_consumers();
            metrics.frags_out.fetch_add(pushed, Ordering::Relaxed);
        }

        if self.completed >= TARGET_PACKETS {
            TickOutcome::Shutdown
        } else if work > 0 {
            TickOutcome::DidWork(work)
        } else {
            TickOutcome::Idle {
                next_deadline_ns: Some(now_ns + 1_000_000),
            }
        }
    }
}

struct DecodeStub {
    slab: SlabAccess,
    from_net: LinkRx<FragDesc>,
    to_mix: LinkTx<FragDesc>,
    to_ack: LinkTx<FragDesc>,
    processed: u64,
    batch: [FragDesc; BATCH_SIZE],
}

impl Tile for DecodeStub {
    fn name(&self) -> &str {
        "decode"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let cap = self
            .to_mix
            .available_credits()
            .min(self.to_ack.available_credits())
            .min(BATCH_SIZE);
        if cap == 0 {
            return TickOutcome::Idle { next_deadline_ns: None };
        }
        let n = self.from_net.drain_batch(&mut self.batch[..cap]);
        if n == 0 {
            return if self.processed >= TARGET_PACKETS {
                TickOutcome::Shutdown
            } else {
                TickOutcome::Idle { next_deadline_ns: None }
            };
        }

        for desc in &self.batch[..n] {
            // Peel in place inside net's 4 KiB slot with zero copies.
            {
                let mut buf = self
                    .slab
                    .try_slot_mut(desc.slot_idx)
                    .expect("decode owns exclusive slot access");
                assert_eq!(buf[0], 0xAA);
                buf[0] = 0xEE;
            }
            let mut fwd = *desc;
            fwd.flags = FragKind::Forward as u16;
            self.to_mix.try_push_no_wake(fwd).expect("credit checked");

            // Emit inline 32-byte HalfKey without allocating any slab slot.
            let ack = FragDesc::inline(FragKind::HalfKey, now_ns, desc.peer_idx, [0x55; 32]);
            self.to_ack.try_push_no_wake(ack).expect("credit checked");
            self.processed += 1;
        }
        self.to_mix.notify_consumers();
        self.to_ack.notify_consumers();
        metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        metrics.frags_out.fetch_add((n * 2) as u64, Ordering::Relaxed);

        if self.processed >= TARGET_PACKETS {
            TickOutcome::Shutdown
        } else {
            TickOutcome::DidWork(n as u32)
        }
    }
}

/// Pre-allocated fixed-capacity mixing wheel holding `FragDesc` entries with zero heap allocation.
struct MixWheelStub {
    from_decode: LinkRx<FragDesc>,
    to_net: LinkTx<FragDesc>,
    wheel: Vec<(u64, FragDesc)>,
    head: usize,
    len: usize,
    released: u64,
    batch: [FragDesc; BATCH_SIZE],
}

impl MixWheelStub {
    fn new(from_decode: LinkRx<FragDesc>, to_net: LinkTx<FragDesc>, capacity: usize) -> Self {
        Self {
            from_decode,
            to_net,
            wheel: vec![(0, FragDesc::default()); capacity],
            head: 0,
            len: 0,
            released: 0,
            batch: [FragDesc::default(); BATCH_SIZE],
        }
    }
}

impl Tile for MixWheelStub {
    fn name(&self) -> &str {
        "mix"
    }

    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let mut work = 0u32;
        let free_space = self.wheel.len() - self.len;
        let n = self
            .from_decode
            .drain_batch(&mut self.batch[..free_space.min(BATCH_SIZE)]);
        for (offset, desc) in self.batch[..n].iter().enumerate() {
            let tail = (self.head + self.len) % self.wheel.len();
            // Deterministic bounded mixing delay (0..10 ms).
            let delay_ns = ((desc.ts_ns.wrapping_add(offset as u64) % 10) + 1) * 1_000_000;
            self.wheel[tail] = (now_ns + delay_ns, *desc);
            self.len += 1;
            work += 1;
        }
        if n > 0 {
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
        }

        let mut sent = 0u64;
        while self.len > 0 && self.to_net.available_credits() > 0 {
            let (due_ns, desc) = self.wheel[self.head];
            if due_ns > now_ns {
                break;
            }
            self.to_net.try_push_no_wake(desc).expect("credit checked");
            self.head = (self.head + 1) % self.wheel.len();
            self.len -= 1;
            self.released += 1;
            sent += 1;
            work += 1;
        }
        if sent > 0 {
            self.to_net.notify_consumers();
            metrics.frags_out.fetch_add(sent, Ordering::Relaxed);
        }

        if self.released >= TARGET_PACKETS {
            TickOutcome::Shutdown
        } else if work > 0 {
            TickOutcome::DidWork(work)
        } else if self.len > 0 {
            TickOutcome::Idle {
                next_deadline_ns: Some(self.wheel[self.head].0),
            }
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

struct AckOutStub {
    from_decode: LinkRx<FragDesc>,
    consumed: u64,
    batch: [FragDesc; BATCH_SIZE],
}

impl Tile for AckOutStub {
    fn name(&self) -> &str {
        "ack_out"
    }

    fn poll(&mut self, _now_ns: u64, metrics: &TileMetrics) -> TickOutcome {
        let n = self.from_decode.drain_batch(&mut self.batch);
        if n > 0 {
            self.consumed += n as u64;
            metrics.frags_in.fetch_add(n as u64, Ordering::Relaxed);
            return if self.consumed >= TARGET_PACKETS {
                TickOutcome::Shutdown
            } else {
                TickOutcome::DidWork(n as u32)
            };
        }
        if self.consumed >= TARGET_PACKETS {
            TickOutcome::Shutdown
        } else {
            TickOutcome::Idle { next_deadline_ns: None }
        }
    }
}

#[test]
fn hot_path_100k_packets_performs_zero_heap_allocations() {
    let mut builder = TopologyBuilder::new(MemoryProfile::Edge);
    let (net_slab, net_access) = builder.add_slab(SlabOwnerId(0), 512).expect("edge net slab");
    let (rx_tx, rx_rx) = builder
        .add_spsc_link::<FragDesc>("net->decode", 256, LinkPolicy::Reliable)
        .expect("rx ring");
    let (fwd_tx, fwd_rx) = builder
        .add_spsc_link::<FragDesc>("decode->mix", 256, LinkPolicy::Reliable)
        .expect("fwd ring");
    let (ack_tx, ack_rx) = builder
        .add_spsc_link::<FragDesc>("decode->ack_out", 256, LinkPolicy::Reliable)
        .expect("ack ring");
    let (tx_tx, tx_rx) = builder
        .add_spsc_link::<FragDesc>("mix->net", 256, LinkPolicy::Reliable)
        .expect("tx ring");

    builder
        .add_tile(
            NetRelayStub {
                slab: net_slab,
                to_decode: rx_tx,
                from_mix: tx_rx,
                sent: 0,
                completed: 0,
                rx_batch: [FragDesc::default(); BATCH_SIZE],
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add net");
    builder
        .add_tile(
            DecodeStub {
                slab: net_access.clone(),
                from_net: rx_rx,
                to_mix: fwd_tx,
                to_ack: ack_tx,
                processed: 0,
                batch: [FragDesc::default(); BATCH_SIZE],
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add decode");
    builder
        .add_tile(MixWheelStub::new(fwd_rx, tx_tx, 512), Placement::CooperativeGroup(0))
        .expect("add mix");
    builder
        .add_tile(
            AckOutStub {
                from_decode: ack_rx,
                consumed: 0,
                batch: [FragDesc::default(); BATCH_SIZE],
            },
            Placement::CooperativeGroup(0),
        )
        .expect("add ack_out");

    let topology = builder.build().expect("valid topology");
    let mut sim = SimRunner::new(topology, 0);
    let report = sim.run_until(10_000_000_000_000);

    let net_snap = report
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "net")
        .expect("net metrics")
        .1;
    let decode_snap = report
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "decode")
        .expect("decode metrics")
        .1;
    let ack_snap = report
        .tile_metrics
        .iter()
        .find(|(n, _)| n == "ack_out")
        .expect("ack metrics")
        .1;

    assert_eq!(net_snap.frags_out, TARGET_PACKETS);
    assert_eq!(net_snap.frags_in, TARGET_PACKETS);
    assert_eq!(decode_snap.frags_in, TARGET_PACKETS);
    assert_eq!(ack_snap.frags_in, TARGET_PACKETS);
    assert_eq!(net_access.in_use(), 0, "all slab slots must be reclaimed");

    let allocs = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(
        allocs, 0,
        "expected exactly zero heap allocations across {TARGET_PACKETS} packets, got {allocs}"
    );
}
