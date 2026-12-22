//! Single-threaded deterministic simulator runner driven by a [`VirtualClock`].

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use crate::{
    runner::DEFAULT_HOUSEKEEPING_INTERVAL,
    tile::{Clock, TickOutcome, TileMetricsSnapshot, VirtualClock},
    topology::{MetricsRegistry, RegisteredTile, Topology},
};

/// Outcome of a completed deterministic simulation run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReport {
    /// Final virtual timestamp reached in nanoseconds.
    pub final_virtual_ns: u64,
    /// Total scheduler rounds executed across the topology.
    pub rounds: u64,
    /// Number of virtual-clock jumps performed when all tiles were idle.
    pub time_jumps: u64,
    /// Per-tile metrics snapshots in deterministic registration order.
    pub tile_metrics: Vec<(String, TileMetricsSnapshot)>,
    /// Deterministic 64-bit FNV-1a digest over all tile metrics for seed-reproducibility checks.
    pub telemetry_hash: u64,
}

/// Runs an entire [`Topology`] deterministically on one thread with an explicit [`VirtualClock`].
///
/// Whenever every active tile returns [`TickOutcome::Idle`], the runner advances the virtual clock
/// directly to the earliest reported `next_deadline_ns`, allowing multi-minute protocol scenarios
/// to execute in milliseconds of wall time.
pub struct SimRunner {
    tiles: Vec<RegisteredTile>,
    active: Vec<bool>,
    clock: Arc<VirtualClock>,
    metrics: MetricsRegistry,
    housekeeping_ns: u64,
    next_housekeeping_ns: u64,
    initialized: bool,
}

impl std::fmt::Debug for SimRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimRunner")
            .field("tile_count", &self.tiles.len())
            .field("now_ns", &self.clock.now_ns())
            .finish()
    }
}

impl SimRunner {
    /// Creates a deterministic simulator for `topology` starting at `start_ns`.
    #[must_use]
    pub fn new(topology: Topology, start_ns: u64) -> Self {
        let clock = Arc::new(VirtualClock::new(start_ns));
        Self::with_clock(topology, clock)
    }

    /// Creates a deterministic simulator sharing `clock` with the caller.
    #[must_use]
    pub fn with_clock(topology: Topology, clock: Arc<VirtualClock>) -> Self {
        let metrics = topology.metrics();
        let tile_count = topology.tiles.len();
        let housekeeping_ns = u64::try_from(DEFAULT_HOUSEKEEPING_INTERVAL.as_nanos()).unwrap_or(u64::MAX);
        let start_ns = clock.now_ns();
        Self {
            tiles: topology.tiles,
            active: vec![true; tile_count],
            clock,
            metrics,
            housekeeping_ns,
            next_housekeeping_ns: start_ns.saturating_add(housekeeping_ns),
            initialized: false,
        }
    }

    /// Overrides the virtual housekeeping interval.
    #[must_use]
    pub fn with_housekeeping_interval(mut self, interval: Duration) -> Self {
        self.housekeeping_ns = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
        self.next_housekeeping_ns = self.clock.now_ns().saturating_add(self.housekeeping_ns);
        self
    }

    /// Returns the shared [`VirtualClock`].
    #[must_use]
    pub fn clock(&self) -> Arc<VirtualClock> {
        Arc::clone(&self.clock)
    }

    /// Returns the lock-free [`MetricsRegistry`].
    #[must_use]
    pub fn metrics(&self) -> MetricsRegistry {
        self.metrics.clone()
    }

    /// Executes the topology deterministically until `end_ns` is reached or all tiles shut down.
    pub fn run_until(&mut self, end_ns: u64) -> SimReport {
        self.ensure_initialized();

        let mut rounds = 0u64;
        let mut time_jumps = 0u64;

        while self.active.iter().any(|&a| a) {
            let now_ns = self.clock.now_ns();
            if now_ns > end_ns {
                break;
            }

            if self.housekeeping_ns > 0 && now_ns >= self.next_housekeeping_ns {
                for (idx, entry) in self.tiles.iter_mut().enumerate() {
                    if self.active[idx] {
                        entry.tile.housekeeping(now_ns, &entry.metrics);
                    }
                }
                self.next_housekeeping_ns = now_ns.saturating_add(self.housekeeping_ns);
            }

            rounds += 1;
            let mut did_work = false;
            let mut next_deadline: Option<u64> = None;

            for (idx, entry) in self.tiles.iter_mut().enumerate() {
                if !self.active[idx] {
                    continue;
                }
                entry.metrics.ticks_total.fetch_add(1, Ordering::Relaxed);
                entry.metrics.last_heartbeat_ns.store(now_ns, Ordering::Relaxed);

                match entry.tile.poll(now_ns, &entry.metrics) {
                    TickOutcome::DidWork(_) => {
                        entry.metrics.work_ticks.fetch_add(1, Ordering::Relaxed);
                        did_work = true;
                    }
                    TickOutcome::Idle { next_deadline_ns } => {
                        if let Some(d) = next_deadline_ns {
                            next_deadline = Some(next_deadline.map_or(d, |cur| cur.min(d)));
                        }
                    }
                    TickOutcome::Shutdown => {
                        self.active[idx] = false;
                    }
                }
            }

            if did_work {
                continue;
            }
            if !self.active.iter().any(|&a| a) {
                break;
            }

            // Advance directly to the earliest future deadline (tile timer or housekeeping).
            let mut candidate = next_deadline;
            if self.housekeeping_ns > 0 && self.next_housekeeping_ns <= end_ns {
                candidate = Some(candidate.map_or(self.next_housekeeping_ns, |cur| cur.min(self.next_housekeeping_ns)));
            }

            match candidate {
                Some(target_ns) if target_ns <= end_ns => {
                    let jump_to = target_ns.max(now_ns.saturating_add(1));
                    if jump_to > end_ns {
                        self.clock.advance_to(end_ns);
                        break;
                    }
                    self.clock.advance_to(jump_to);
                    time_jumps += 1;
                }
                _ => {
                    self.clock.advance_to(end_ns);
                    break;
                }
            }
        }

        let final_ns = self.clock.now_ns();
        for entry in &mut self.tiles {
            entry.tile.shutdown(final_ns);
        }

        let tile_metrics = self.metrics.snapshots();
        let telemetry_hash = hash_metrics(&tile_metrics);
        SimReport {
            final_virtual_ns: final_ns,
            rounds,
            time_jumps,
            tile_metrics,
            telemetry_hash,
        }
    }

    fn ensure_initialized(&mut self) {
        if self.initialized {
            return;
        }
        let start_ns = self.clock.now_ns();
        for entry in &mut self.tiles {
            entry.tile.init(start_ns);
            entry.metrics.last_heartbeat_ns.store(start_ns, Ordering::Relaxed);
        }
        self.initialized = true;
    }
}

fn hash_metrics(snapshots: &[(String, TileMetricsSnapshot)]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    let mix_u64 = |h: &mut u64, v: u64| {
        for byte in v.to_le_bytes() {
            *h ^= u64::from(byte);
            *h = h.wrapping_mul(FNV_PRIME);
        }
    };

    for (name, snap) in snapshots {
        for byte in name.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        mix_u64(&mut hash, snap.ticks_total);
        mix_u64(&mut hash, snap.work_ticks);
        mix_u64(&mut hash, snap.frags_in);
        mix_u64(&mut hash, snap.frags_out);
        mix_u64(&mut hash, snap.drops_backpressure);
        mix_u64(&mut hash, snap.credit_stalls);
        mix_u64(&mut hash, snap.last_heartbeat_ns);
    }
    hash
}
