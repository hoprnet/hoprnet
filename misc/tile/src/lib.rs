//! Lock-free tile runtime, fixed-slot packet slabs, and deterministic runners for HOPR.
//!
//! Each protocol component implements [`Tile`] as a single-owner synchronous state machine.
//! Tiles exchange 64-byte [`FragDesc`] metadata descriptors across bounded SPSC/SPMC rings and
//! hold fixed-size packet payloads inside pre-allocated 4 KiB [`SlabArena`] slots.

pub mod desc;
#[cfg(feature = "edge-tokio")]
pub mod edge;
pub mod error;
pub mod ring;
pub mod runner;
pub mod slab;
pub mod tile;
pub mod topology;

pub use desc::{FragDesc, FragKind, HOPR_PACKET_SIZE, NO_SLOT, SLOT_META_HEADROOM, SLOT_SIZE, SlabOwnerId};
#[cfg(feature = "edge-tokio")]
pub use edge::EdgeTokioRuntime;
pub use error::{PushError, TileError};
pub use ring::{
    CachePadded, LinkPolicy, LinkRx, LinkTx, RingStats, TileWaker, ring_memory_bytes, spmc_ring, spsc_ring,
};
pub use runner::{
    DEFAULT_HOUSEKEEPING_INTERVAL, SpinPolicy, StopHandle,
    cooperative::{CooperativeConfig, CooperativeRunner},
    sim::{SimReport, SimRunner},
    threaded::{ThreadedConfig, ThreadedRunner},
};
pub use slab::{FreeTx, SlabAccess, SlabArena, SlabOwner, SlotMut, SlotRef};
pub use tile::{Clock, SystemClock, TickOutcome, Tile, TileMetrics, TileMetricsSnapshot, VirtualClock};
pub use topology::{MemoryProfile, MetricsRegistry, Placement, Topology, TopologyBuilder, TopologySummary};
