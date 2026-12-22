//! Execution backends that drive a validated [`crate::Topology`].

pub mod cooperative;
pub mod sim;
pub mod threaded;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::ring::TileWaker;

/// Default interval between [`crate::Tile::housekeeping`] invocations.
pub const DEFAULT_HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(100);

/// Controls how long a dedicated worker thread spins on idle before parking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpinPolicy {
    /// Park immediately after confirming no work remains (best for shared VPS and battery hosts).
    ImmediatePark,
    /// Spin with `std::hint::spin_loop` up to `budget` before parking (best for dedicated relays).
    Adaptive {
        /// Maximum idle spin duration before parking.
        budget: Duration,
    },
}

impl Default for SpinPolicy {
    fn default() -> Self {
        Self::Adaptive {
            budget: Duration::from_micros(50),
        }
    }
}

/// Handle used to signal graceful shutdown to a running [`threaded::ThreadedRunner`] or
/// [`cooperative::CooperativeRunner`].
#[derive(Debug, Clone)]
pub struct StopHandle {
    stopped: Arc<AtomicBool>,
    wakers: Arc<Vec<Arc<TileWaker>>>,
}

impl StopHandle {
    pub(crate) fn new(stopped: Arc<AtomicBool>, wakers: Vec<Arc<TileWaker>>) -> Self {
        Self {
            stopped,
            wakers: Arc::new(wakers),
        }
    }

    /// Requests every worker thread to stop after its current tick and wakes parked threads.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        for waker in self.wakers.iter() {
            waker.force_wake();
        }
    }

    /// Returns `true` if shutdown has already been requested.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}
