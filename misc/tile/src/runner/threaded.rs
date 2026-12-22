//! Dedicated OS-thread runner for server nodes (`hoprd` Relay and Exit).

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    error::TileError,
    runner::{DEFAULT_HOUSEKEEPING_INTERVAL, SpinPolicy, StopHandle},
    tile::{Clock, SystemClock, TickOutcome},
    topology::{MetricsRegistry, RegisteredTile, Topology},
};

/// Configuration for [`ThreadedRunner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadedConfig {
    /// Idle spin-vs-park policy applied to every tile thread.
    pub spin_policy: SpinPolicy,
    /// Interval between [`crate::Tile::housekeeping`] calls.
    pub housekeeping_interval: Duration,
}

impl Default for ThreadedConfig {
    fn default() -> Self {
        Self {
            spin_policy: SpinPolicy::default(),
            housekeeping_interval: DEFAULT_HOUSEKEEPING_INTERVAL,
        }
    }
}

/// Executes each tile in a [`Topology`] on its own dedicated OS thread.
#[derive(Debug)]
pub struct ThreadedRunner {
    stop: StopHandle,
    metrics: MetricsRegistry,
    handles: Vec<(String, JoinHandle<()>)>,
}

impl ThreadedRunner {
    /// Starts one OS thread per tile in `topology` using [`SystemClock`].
    ///
    /// # Errors
    /// Returns [`TileError::RuntimeInit`] if spawning any OS thread fails.
    pub fn start(topology: Topology, config: ThreadedConfig) -> Result<Self, TileError> {
        let clock = Arc::new(SystemClock::new());
        Self::start_with_clock(topology, config, clock)
    }

    /// Starts one OS thread per tile in `topology` using a caller-supplied [`Clock`].
    ///
    /// # Errors
    /// Returns [`TileError::RuntimeInit`] if spawning any OS thread fails.
    pub fn start_with_clock<C: Clock>(
        topology: Topology,
        config: ThreadedConfig,
        clock: Arc<C>,
    ) -> Result<Self, TileError> {
        let metrics = topology.metrics();
        let stopped = Arc::new(AtomicBool::new(false));
        let wakers: Vec<_> = topology.tiles.iter().map(|t| Arc::clone(&t.waker)).collect();
        let stop = StopHandle::new(Arc::clone(&stopped), wakers);

        let mut handles = Vec::with_capacity(topology.tiles.len());
        for entry in topology.tiles {
            let tile_name = entry.tile.name().to_owned();
            let thread_name = format!("tile-{tile_name}");
            let stop_flag = Arc::clone(&stopped);
            let tile_clock = Arc::clone(&clock);
            let join = thread::Builder::new()
                .name(thread_name.clone())
                .spawn(move || run_tile_loop(entry, config, tile_clock, stop_flag))
                .map_err(|err| TileError::RuntimeInit {
                    context: thread_name,
                    reason: err.to_string(),
                })?;
            handles.push((tile_name, join));
        }

        Ok(Self { stop, metrics, handles })
    }

    /// Returns a cloneable [`StopHandle`] that triggers graceful shutdown.
    #[must_use]
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// Returns the lock-free [`MetricsRegistry`] for live tile telemetry.
    #[must_use]
    pub fn metrics(&self) -> MetricsRegistry {
        self.metrics.clone()
    }

    /// Requests shutdown and waits for every tile thread to finish its teardown.
    ///
    /// # Errors
    /// Returns [`TileError::WorkerPanicked`] if any tile thread panicked.
    pub fn stop_and_join(self) -> Result<(), TileError> {
        self.stop.stop();
        self.join()
    }

    /// Waits for all tile threads to exit on their own (via [`TickOutcome::Shutdown`] or [`StopHandle::stop`]).
    ///
    /// # Errors
    /// Returns [`TileError::WorkerPanicked`] if any tile thread panicked.
    pub fn join(self) -> Result<(), TileError> {
        let mut first_panic = None;
        for (name, handle) in self.handles {
            if handle.join().is_err() && first_panic.is_none() {
                first_panic = Some(TileError::WorkerPanicked { worker: name });
            }
        }
        match first_panic {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn run_tile_loop<C: Clock>(mut entry: RegisteredTile, config: ThreadedConfig, clock: Arc<C>, stopped: Arc<AtomicBool>) {
    entry.waker.register_current_thread();
    let _placement = entry.placement;

    let init_ns = clock.now_ns();
    entry.tile.init(init_ns);
    entry.metrics.last_heartbeat_ns.store(init_ns, Ordering::Relaxed);

    let housekeeping_ns = u64::try_from(config.housekeeping_interval.as_nanos()).unwrap_or(u64::MAX);
    let spin_budget_ns = match config.spin_policy {
        SpinPolicy::ImmediatePark => 0,
        SpinPolicy::Adaptive { budget } => u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX),
    };

    let mut next_housekeeping_ns = init_ns.saturating_add(housekeeping_ns);
    let mut idle_since_ns: Option<u64> = None;

    while !stopped.load(Ordering::Acquire) {
        let now_ns = clock.now_ns();
        entry.metrics.ticks_total.fetch_add(1, Ordering::Relaxed);
        entry.metrics.last_heartbeat_ns.store(now_ns, Ordering::Relaxed);

        if now_ns >= next_housekeeping_ns {
            entry.tile.housekeeping(now_ns, &entry.metrics);
            next_housekeeping_ns = now_ns.saturating_add(housekeeping_ns);
        }

        match entry.tile.poll(now_ns, &entry.metrics) {
            TickOutcome::DidWork(_) => {
                let end_ns = clock.now_ns();
                entry.metrics.work_ticks.fetch_add(1, Ordering::Relaxed);
                entry
                    .metrics
                    .busy_ns
                    .fetch_add(end_ns.saturating_sub(now_ns), Ordering::Relaxed);
                idle_since_ns = None;
            }
            TickOutcome::Shutdown => break,
            TickOutcome::Idle { next_deadline_ns } => {
                let start = *idle_since_ns.get_or_insert(now_ns);
                if spin_budget_ns > 0 && now_ns.saturating_sub(start) < spin_budget_ns {
                    std::hint::spin_loop();
                    continue;
                }

                // Arm before a final re-poll so any concurrent push either becomes visible in
                // the re-poll or unparks this thread via the Dekker barrier.
                entry.waker.arm();
                if stopped.load(Ordering::Acquire) {
                    entry.waker.disarm();
                    break;
                }

                let check_ns = clock.now_ns();
                match entry.tile.poll(check_ns, &entry.metrics) {
                    TickOutcome::DidWork(_) => {
                        entry.waker.disarm();
                        entry.metrics.ticks_total.fetch_add(1, Ordering::Relaxed);
                        entry.metrics.work_ticks.fetch_add(1, Ordering::Relaxed);
                        idle_since_ns = None;
                        continue;
                    }
                    TickOutcome::Shutdown => {
                        entry.waker.disarm();
                        break;
                    }
                    TickOutcome::Idle {
                        next_deadline_ns: updated_deadline,
                    } => {
                        let deadline = min_deadline(
                            min_deadline(next_deadline_ns, updated_deadline),
                            Some(next_housekeeping_ns),
                        );
                        if let Some(target_ns) = deadline {
                            let wait_ns = target_ns.saturating_sub(check_ns);
                            if wait_ns > 0 {
                                thread::park_timeout(Duration::from_nanos(wait_ns));
                            }
                        } else {
                            thread::park();
                        }
                        entry.waker.disarm();
                        idle_since_ns = None;
                    }
                }
            }
        }
    }

    entry.tile.shutdown(clock.now_ns());
}

#[inline]
fn min_deadline(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}
