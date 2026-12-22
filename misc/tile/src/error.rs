//! Error types for the tile runtime, ring buffers, slabs, and topology validation.

use std::fmt;

/// Error returned by tile configuration, ring setup, slab access, or runner startup.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TileError {
    /// A ring depth or slab capacity was smaller than 2 or not a power of two.
    InvalidCapacity {
        /// Human-readable name of the ring or slab.
        name: String,
        /// Rejected capacity value.
        capacity: usize,
    },
    /// A ring was created with zero consumers.
    NoConsumers {
        /// Name of the link.
        name: String,
    },
    /// Two slabs were registered with the same owner identifier.
    DuplicateSlabOwner {
        /// Conflicting slab owner identifier.
        owner: u16,
    },
    /// Two tiles were registered with the same name.
    DuplicateTileName {
        /// Conflicting tile name.
        name: String,
    },
    /// A slot index exceeded the slab capacity.
    SlotOutOfBounds {
        /// Requested slot index.
        slot_idx: u32,
        /// Number of slots in the slab.
        capacity: usize,
    },
    /// A slot is currently borrowed exclusively or incompatibly by another caller.
    SlotBusy {
        /// Slab owner identifier.
        owner: u16,
        /// Contested slot index.
        slot_idx: u32,
    },
    /// Total pre-allocated slab and ring memory exceeded the configured profile ceiling.
    MemoryBudgetExceeded {
        /// Required pre-allocated bytes.
        required_bytes: usize,
        /// Configured budget ceiling in bytes.
        budget_bytes: usize,
    },
    /// A link in the topology has no consumer attached to it.
    UnconsumedLink {
        /// Name of the orphaned link.
        name: String,
    },
    /// The topology contains no tiles to execute.
    EmptyTopology,
    /// Spawning an OS worker thread or initializing an edge runtime failed.
    RuntimeInit {
        /// Component that failed to start.
        context: String,
        /// Underlying failure message.
        reason: String,
    },
    /// A worker thread panicked while executing a tile.
    WorkerPanicked {
        /// Name of the tile or cooperative group that panicked.
        worker: String,
    },
}

impl fmt::Display for TileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapacity { name, capacity } => {
                write!(f, "invalid power-of-two capacity {capacity} for {name}")
            }
            Self::NoConsumers { name } => write!(f, "link {name} must have at least one consumer"),
            Self::DuplicateSlabOwner { owner } => write!(f, "duplicate slab owner id {owner}"),
            Self::DuplicateTileName { name } => write!(f, "duplicate tile name {name}"),
            Self::SlotOutOfBounds { slot_idx, capacity } => {
                write!(f, "slot index {slot_idx} out of bounds for slab capacity {capacity}")
            }
            Self::SlotBusy { owner, slot_idx } => {
                write!(f, "slab {owner} slot {slot_idx} is already borrowed")
            }
            Self::MemoryBudgetExceeded {
                required_bytes,
                budget_bytes,
            } => write!(
                f,
                "pre-allocated memory {required_bytes} bytes exceeds budget {budget_bytes} bytes"
            ),
            Self::UnconsumedLink { name } => write!(f, "link {name} has no registered consumer"),
            Self::EmptyTopology => write!(f, "topology contains no tiles"),
            Self::RuntimeInit { context, reason } => write!(f, "failed to start {context}: {reason}"),
            Self::WorkerPanicked { worker } => write!(f, "tile worker {worker} panicked"),
        }
    }
}

impl std::error::Error for TileError {}

/// Outcome returned when pushing an item into a bounded ring cannot succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError<T> {
    /// Reliable link is full; the caller retains ownership of the item to retry later.
    Full(T),
    /// Drop-newest link is full; the ring recorded the drop and discarded the item.
    Dropped,
}

impl<T> fmt::Display for PushError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => write!(f, "reliable ring is full"),
            Self::Dropped => write!(f, "drop-newest ring discarded item"),
        }
    }
}

impl<T: fmt::Debug> std::error::Error for PushError<T> {}
