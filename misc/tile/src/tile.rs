//! Synchronous tile trait, monotonic clocks, and lock-free per-tile telemetry counters.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use crate::ring::TileWaker;

/// Monotonic nanosecond clock injected into tiles and runners.
pub trait Clock: Send + Sync + 'static {
    /// Returns the current monotonic timestamp in nanoseconds.
    fn now_ns(&self) -> u64;
}

/// Real monotonic clock backed by [`std::time::Instant`].
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// Creates a monotonic clock anchored at the current instant.
    #[must_use]
    pub fn new() -> Self {
        Self { origin: Instant::now() }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    #[inline]
    fn now_ns(&self) -> u64 {
        let nanos = self.origin.elapsed().as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }
}

/// Deterministic virtual clock driven explicitly by [`crate::SimRunner`].
#[derive(Debug, Default)]
pub struct VirtualClock {
    now_ns: AtomicU64,
}

impl VirtualClock {
    /// Creates a virtual clock starting at `start_ns`.
    #[must_use]
    pub const fn new(start_ns: u64) -> Self {
        Self {
            now_ns: AtomicU64::new(start_ns),
        }
    }

    /// Advances the virtual clock to `target_ns` if `target_ns` is ahead of the current time.
    pub fn advance_to(&self, target_ns: u64) {
        let _ = self.now_ns.fetch_max(target_ns, Ordering::AcqRel);
    }

    /// Advances the virtual clock by `delta_ns`.
    pub fn advance_by(&self, delta_ns: u64) {
        self.now_ns.fetch_add(delta_ns, Ordering::AcqRel);
    }
}

impl Clock for VirtualClock {
    #[inline]
    fn now_ns(&self) -> u64 {
        self.now_ns.load(Ordering::Acquire)
    }
}

/// Cache-line-aligned atomic telemetry block owned by one tile and read lock-free by `mgmt`.
#[repr(C, align(64))]
#[derive(Debug, Default)]
pub struct TileMetrics {
    /// Total `poll` invocations executed by the runner.
    pub ticks_total: AtomicU64,
    /// `poll` invocations that returned [`TickOutcome::DidWork`].
    pub work_ticks: AtomicU64,
    /// Total fragments consumed across all input rings.
    pub frags_in: AtomicU64,
    /// Total fragments published across all output rings.
    pub frags_out: AtomicU64,
    /// Total fragments dropped due to backpressure or slab exhaustion.
    pub drops_backpressure: AtomicU64,
    /// Total times the tile stalled waiting for reliable link credit.
    pub credit_stalls: AtomicU64,
    /// Cumulative nanoseconds spent inside [`Tile::poll`] on work ticks.
    pub busy_ns: AtomicU64,
    /// Monotonic timestamp in nanoseconds of the tile's last heartbeat.
    pub last_heartbeat_ns: AtomicU64,
}

impl TileMetrics {
    /// Creates a zeroed metrics block.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ticks_total: AtomicU64::new(0),
            work_ticks: AtomicU64::new(0),
            frags_in: AtomicU64::new(0),
            frags_out: AtomicU64::new(0),
            drops_backpressure: AtomicU64::new(0),
            credit_stalls: AtomicU64::new(0),
            busy_ns: AtomicU64::new(0),
            last_heartbeat_ns: AtomicU64::new(0),
        }
    }

    /// Captures a point-in-time copy of all counters without acquiring any lock.
    #[must_use]
    pub fn snapshot(&self) -> TileMetricsSnapshot {
        TileMetricsSnapshot {
            ticks_total: self.ticks_total.load(Ordering::Relaxed),
            work_ticks: self.work_ticks.load(Ordering::Relaxed),
            frags_in: self.frags_in.load(Ordering::Relaxed),
            frags_out: self.frags_out.load(Ordering::Relaxed),
            drops_backpressure: self.drops_backpressure.load(Ordering::Relaxed),
            credit_stalls: self.credit_stalls.load(Ordering::Relaxed),
            busy_ns: self.busy_ns.load(Ordering::Relaxed),
            last_heartbeat_ns: self.last_heartbeat_ns.load(Ordering::Relaxed),
        }
    }
}

/// Plain copyable snapshot of [`TileMetrics`] for state dumps, Prometheus export, or assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TileMetricsSnapshot {
    /// Total `poll` invocations executed.
    pub ticks_total: u64,
    /// `poll` invocations that performed work.
    pub work_ticks: u64,
    /// Total fragments consumed.
    pub frags_in: u64,
    /// Total fragments published.
    pub frags_out: u64,
    /// Total backpressure or slab-exhaustion drops.
    pub drops_backpressure: u64,
    /// Total reliable credit stalls.
    pub credit_stalls: u64,
    /// Cumulative busy time in nanoseconds.
    pub busy_ns: u64,
    /// Timestamp in nanoseconds of the most recent heartbeat.
    pub last_heartbeat_ns: u64,
}

/// Result returned by [`Tile::poll`] guiding how the runner schedules the next tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// Tile processed `u32` units of work and should remain hot.
    DidWork(u32),
    /// Tile had no ready work; optional monotonic deadline in nanoseconds for its next timer.
    Idle {
        /// Earliest timestamp in nanoseconds when the tile needs to run again.
        next_deadline_ns: Option<u64>,
    },
    /// Tile completed its work and requests graceful shutdown.
    Shutdown,
}

/// Synchronous, single-owner worker unit executed by a tile runner.
///
/// Implementations own their mutable state exclusively without locks or `async`. All I/O, timers,
/// and cross-tile communication enter through bounded rings and the injected `now_ns` clock.
pub trait Tile: Send + 'static {
    /// Unique static or descriptive name identifying this tile in logs and telemetry.
    fn name(&self) -> &str;

    /// Attaches the runner's [`TileWaker`] to any incoming [`crate::LinkRx`] rings owned by this tile.
    fn attach_waker(&mut self, _waker: &Arc<TileWaker>) {}

    /// Initializes tile state once before the runner begins polling.
    fn init(&mut self, _now_ns: u64) {}

    /// Processes one bounded batch of incoming ring descriptors and due timers at `now_ns`.
    fn poll(&mut self, now_ns: u64, metrics: &TileMetrics) -> TickOutcome;

    /// Runs periodic low-frequency maintenance (for example, expiring stale state).
    fn housekeeping(&mut self, _now_ns: u64, _metrics: &TileMetrics) {}

    /// Performs graceful teardown once the runner stops polling (for example, flushing state).
    fn shutdown(&mut self, _now_ns: u64) {}
}

const _: () = {
    assert!(std::mem::align_of::<TileMetrics>() == 64);
};
