//! Event-driven cooperative runner for battery- and RAM-constrained hosts (`edge-client`).

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    error::TileError,
    runner::{DEFAULT_HOUSEKEEPING_INTERVAL, StopHandle},
    tile::{Clock, SystemClock, TickOutcome},
    topology::{MetricsRegistry, Placement, RegisteredTile, Topology},
};

/// Configuration for [`CooperativeRunner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CooperativeConfig {
    /// Interval between [`crate::Tile::housekeeping`] calls.
    pub housekeeping_interval: Duration,
}

impl Default for CooperativeConfig {
    fn default() -> Self {
        Self {
            housekeeping_interval: DEFAULT_HOUSEKEEPING_INTERVAL,
        }
    }
}

/// Runs tiles cooperatively on one OS thread per [`Placement::CooperativeGroup`], sleeping with
/// zero busy-spinning whenever all tiles in a group are idle.
///
/// Tiles placed with [`Placement::Dedicated`] fall into group `0` when executed on this runner,
/// allowing the exact same topology to switch cleanly between server and edge deployments.
#[derive(Debug)]
pub struct CooperativeRunner {
    stop: StopHandle,
    metrics: MetricsRegistry,
    handles: Vec<(String, JoinHandle<()>)>,
}

impl CooperativeRunner {
    /// Starts one event-driven OS thread per cooperative group using [`SystemClock`].
    ///
    /// # Errors
    /// Returns [`TileError::RuntimeInit`] if spawning any group thread fails.
    pub fn start(topology: Topology, config: CooperativeConfig) -> Result<Self, TileError> {
        let clock = Arc::new(SystemClock::new());
        Self::start_with_clock(topology, config, clock)
    }

    /// Starts one event-driven OS thread per cooperative group using a caller-supplied [`Clock`].
    ///
    /// # Errors
    /// Returns [`TileError::RuntimeInit`] if spawning any group thread fails.
    pub fn start_with_clock<C: Clock>(
        topology: Topology,
        config: CooperativeConfig,
        clock: Arc<C>,
    ) -> Result<Self, TileError> {
        let metrics = topology.metrics();
        let stopped = Arc::new(AtomicBool::new(false));
        let wakers: Vec<_> = topology.tiles.iter().map(|t| Arc::clone(&t.waker)).collect();
        let stop = StopHandle::new(Arc::clone(&stopped), wakers);

        let mut groups: BTreeMap<u8, Vec<RegisteredTile>> = BTreeMap::new();
        for entry in topology.tiles {
            let group_id = match entry.placement {
                Placement::CooperativeGroup(id) => id,
                Placement::Dedicated { .. } => 0,
            };
            groups.entry(group_id).or_default().push(entry);
        }

        let mut handles = Vec::with_capacity(groups.len());
        for (group_id, tiles) in groups {
            let worker_name = format!("tile-coop-{group_id}");
            let stop_flag = Arc::clone(&stopped);
            let group_clock = Arc::clone(&clock);
            let join = thread::Builder::new()
                .name(worker_name.clone())
                .spawn(move || run_group_loop(tiles, config, group_clock, stop_flag))
                .map_err(|err| TileError::RuntimeInit {
                    context: worker_name.clone(),
                    reason: err.to_string(),
                })?;
            handles.push((worker_name, join));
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

    /// Returns the number of OS threads spawned across all cooperative groups.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.handles.len()
    }

    /// Requests shutdown and waits for every group thread to finish its teardown.
    ///
    /// # Errors
    /// Returns [`TileError::WorkerPanicked`] if any group thread panicked.
    pub fn stop_and_join(self) -> Result<(), TileError> {
        self.stop.stop();
        self.join()
    }

    /// Waits for all cooperative group threads to finish.
    ///
    /// # Errors
    /// Returns [`TileError::WorkerPanicked`] if any group thread panicked.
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

fn run_group_loop<C: Clock>(
    mut tiles: Vec<RegisteredTile>,
    config: CooperativeConfig,
    clock: Arc<C>,
    stopped: Arc<AtomicBool>,
) {
    for entry in &tiles {
        entry.waker.register_current_thread();
    }

    let init_ns = clock.now_ns();
    for entry in &mut tiles {
        entry.tile.init(init_ns);
        entry.metrics.last_heartbeat_ns.store(init_ns, Ordering::Relaxed);
    }

    let housekeeping_ns = u64::try_from(config.housekeeping_interval.as_nanos()).unwrap_or(u64::MAX);
    let mut next_housekeeping_ns = init_ns.saturating_add(housekeeping_ns);
    let mut active = vec![true; tiles.len()];

    while !stopped.load(Ordering::Acquire) && active.iter().any(|&a| a) {
        let now_ns = clock.now_ns();
        if now_ns >= next_housekeeping_ns {
            for (idx, entry) in tiles.iter_mut().enumerate() {
                if active[idx] {
                    entry.tile.housekeeping(now_ns, &entry.metrics);
                }
            }
            next_housekeeping_ns = now_ns.saturating_add(housekeeping_ns);
        }

        let (did_work, earliest_deadline) = poll_group_once(&mut tiles, &mut active, &clock);
        if did_work {
            continue;
        }
        if !active.iter().any(|&a| a) || stopped.load(Ordering::Acquire) {
            break;
        }

        // Arm every tile waker in this group before one final confirmation pass so an incoming
        // ring push from an edge tile never misses a wake.
        for entry in &tiles {
            entry.waker.arm();
        }
        if stopped.load(Ordering::Acquire) {
            for entry in &tiles {
                entry.waker.disarm();
            }
            break;
        }

        let (recheck_work, recheck_deadline) = poll_group_once(&mut tiles, &mut active, &clock);
        if recheck_work || !active.iter().any(|&a| a) {
            for entry in &tiles {
                entry.waker.disarm();
            }
            continue;
        }

        let wake_deadline = min_deadline(
            min_deadline(earliest_deadline, recheck_deadline),
            Some(next_housekeeping_ns),
        );
        let before_park_ns = clock.now_ns();
        if let Some(target_ns) = wake_deadline {
            let wait_ns = target_ns.saturating_sub(before_park_ns);
            if wait_ns > 0 {
                thread::park_timeout(Duration::from_nanos(wait_ns));
            }
        } else {
            thread::park();
        }

        for entry in &tiles {
            entry.waker.disarm();
        }
    }

    let end_ns = clock.now_ns();
    for entry in &mut tiles {
        entry.tile.shutdown(end_ns);
    }
}

fn poll_group_once<C: Clock>(tiles: &mut [RegisteredTile], active: &mut [bool], clock: &Arc<C>) -> (bool, Option<u64>) {
    let mut did_work = false;
    let mut earliest_deadline: Option<u64> = None;

    for (idx, entry) in tiles.iter_mut().enumerate() {
        if !active[idx] {
            continue;
        }
        let now_ns = clock.now_ns();
        entry.metrics.ticks_total.fetch_add(1, Ordering::Relaxed);
        entry.metrics.last_heartbeat_ns.store(now_ns, Ordering::Relaxed);

        match entry.tile.poll(now_ns, &entry.metrics) {
            TickOutcome::DidWork(_) => {
                let end_ns = clock.now_ns();
                entry.metrics.work_ticks.fetch_add(1, Ordering::Relaxed);
                entry
                    .metrics
                    .busy_ns
                    .fetch_add(end_ns.saturating_sub(now_ns), Ordering::Relaxed);
                did_work = true;
            }
            TickOutcome::Idle { next_deadline_ns } => {
                earliest_deadline = min_deadline(earliest_deadline, next_deadline_ns);
            }
            TickOutcome::Shutdown => {
                active[idx] = false;
            }
        }
    }

    (did_work, earliest_deadline)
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
