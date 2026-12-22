//! Topology builder, memory profiles, validation, and lock-free metrics registry.

use std::{collections::HashSet, sync::Arc};

use crate::{
    desc::SlabOwnerId,
    error::TileError,
    ring::{LinkPolicy, LinkRx, LinkTx, TileWaker, ring_memory_bytes, spmc_ring, spsc_ring},
    slab::{SlabAccess, SlabArena, SlabOwner},
    tile::{Tile, TileMetrics, TileMetricsSnapshot},
};

/// Pre-allocated memory budget profile matching HOPR deployment targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemoryProfile {
    /// Lightweight VPN client profile (`edge-client`): 4.5 MiB hard ceiling.
    Edge,
    /// Standard relay or exit node (`hoprd` on DappNode or VPS): 48 MiB ceiling.
    Relay,
    /// High-throughput multi-core relay or exit node: 160 MiB ceiling.
    HighThroughput,
    /// Explicit operator or test memory ceiling in bytes.
    Custom {
        /// Maximum allowed pre-allocated bytes across slabs and rings.
        budget_bytes: usize,
    },
}

impl MemoryProfile {
    /// Returns the hard ceiling in bytes for pre-allocated slabs and rings.
    #[must_use]
    pub const fn budget_bytes(self) -> usize {
        match self {
            Self::Edge => 4_718_592,             // 4.5 MiB
            Self::Relay => 50_331_648,           // 48 MiB
            Self::HighThroughput => 184_549_376, // 176 MiB
            Self::Custom { budget_bytes } => budget_bytes,
        }
    }

    /// Returns the recommended power-of-two `net` slab slot count for this profile.
    #[must_use]
    pub const fn recommended_net_slots(self) -> usize {
        match self {
            Self::Edge => 512,
            Self::Relay => 8_192,
            Self::HighThroughput => 32_768,
            Self::Custom { .. } => 1_024,
        }
    }

    /// Returns the recommended `encode` slab slot count for this profile.
    #[must_use]
    pub const fn recommended_encode_slots(self) -> usize {
        match self {
            Self::Edge => 256,
            Self::Relay => 2_048,
            Self::HighThroughput => 8_192,
            Self::Custom { .. } => 512,
        }
    }
}

/// Execution placement hint describing how a runner assigns a tile to OS threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placement {
    /// Runs on its own dedicated OS thread under [`crate::ThreadedRunner`].
    Dedicated {
        /// Optional Linux CPU core index for thread affinity.
        core: Option<usize>,
    },
    /// Shares one event-driven OS thread with other tiles in the same group under [`crate::CooperativeRunner`].
    CooperativeGroup(u8),
}

impl Default for Placement {
    fn default() -> Self {
        Self::Dedicated { core: None }
    }
}

/// Lock-free registry of every tile's [`TileMetrics`] block in a running topology.
#[derive(Debug, Clone, Default)]
pub struct MetricsRegistry {
    entries: Arc<Vec<(String, Arc<TileMetrics>)>>,
}

impl MetricsRegistry {
    /// Returns a point-in-time snapshot of all tile metrics without acquiring any lock.
    #[must_use]
    pub fn snapshots(&self) -> Vec<(String, TileMetricsSnapshot)> {
        self.entries
            .iter()
            .map(|(name, metrics)| (name.clone(), metrics.snapshot()))
            .collect()
    }

    /// Returns the metrics snapshot for one named tile, if present.
    #[must_use]
    pub fn snapshot_of(&self, tile_name: &str) -> Option<TileMetricsSnapshot> {
        self.entries
            .iter()
            .find(|(name, _)| name == tile_name)
            .map(|(_, metrics)| metrics.snapshot())
    }
}

/// Summary of pre-allocated memory and registered components in a validated [`Topology`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologySummary {
    /// Memory profile enforced at build time.
    pub profile: MemoryProfile,
    /// Total bytes pre-allocated for slabs and rings.
    pub allocated_bytes: usize,
    /// Number of registered slabs.
    pub slab_count: usize,
    /// Number of registered ring links.
    pub link_count: usize,
    /// Number of registered tiles.
    pub tile_count: usize,
}

pub(crate) struct RegisteredTile {
    pub(crate) tile: Box<dyn Tile>,
    pub(crate) placement: Placement,
    pub(crate) metrics: Arc<TileMetrics>,
    pub(crate) waker: Arc<TileWaker>,
}

impl std::fmt::Debug for RegisteredTile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredTile")
            .field("name", &self.tile.name())
            .field("placement", &self.placement)
            .finish()
    }
}

/// Validated graph of tiles, slabs, and lock-free metrics ready to pass to any runner.
pub struct Topology {
    pub(crate) tiles: Vec<RegisteredTile>,
    summary: TopologySummary,
    metrics: MetricsRegistry,
}

impl std::fmt::Debug for Topology {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Topology").field("summary", &self.summary).finish()
    }
}

impl Topology {
    /// Returns the startup memory and component summary for this topology.
    #[must_use]
    pub fn summary(&self) -> &TopologySummary {
        &self.summary
    }

    /// Returns the lock-free [`MetricsRegistry`] for live inspection.
    #[must_use]
    pub fn metrics(&self) -> MetricsRegistry {
        self.metrics.clone()
    }
}

/// Builder that allocates slabs and rings against a [`MemoryProfile`] and registers tiles.
#[derive(Debug)]
pub struct TopologyBuilder {
    profile: MemoryProfile,
    allocated_bytes: usize,
    slab_owners: HashSet<SlabOwnerId>,
    tile_names: HashSet<String>,
    link_count: usize,
    tiles: Vec<RegisteredTile>,
}

impl TopologyBuilder {
    /// Creates a topology builder enforcing `profile`.
    #[must_use]
    pub fn new(profile: MemoryProfile) -> Self {
        Self {
            profile,
            allocated_bytes: 0,
            slab_owners: HashSet::new(),
            tile_names: HashSet::new(),
            link_count: 0,
            tiles: Vec::new(),
        }
    }

    /// Allocates a new fixed-slot [`SlabArena`] and accounts its size against the profile budget.
    ///
    /// # Errors
    /// Returns [`TileError::DuplicateSlabOwner`], [`TileError::InvalidCapacity`], or
    /// [`TileError::MemoryBudgetExceeded`].
    pub fn add_slab(&mut self, owner: SlabOwnerId, slot_count: usize) -> Result<(SlabOwner, SlabAccess), TileError> {
        if self.slab_owners.contains(&owner) {
            return Err(TileError::DuplicateSlabOwner { owner: owner.0 });
        }
        let slab_bytes = SlabArena::memory_bytes(slot_count);
        self.reserve_bytes(slab_bytes)?;
        let pair = SlabArena::try_new(owner, slot_count)?;
        self.slab_owners.insert(owner);
        Ok(pair)
    }

    /// Allocates a bounded SPSC ring and accounts its size against the profile budget.
    ///
    /// # Errors
    /// Returns [`TileError::InvalidCapacity`] or [`TileError::MemoryBudgetExceeded`].
    pub fn add_spsc_link<T: Copy + Default + Send>(
        &mut self,
        name: &str,
        depth: usize,
        policy: LinkPolicy,
    ) -> Result<(LinkTx<T>, LinkRx<T>), TileError> {
        let bytes = ring_memory_bytes::<T>(depth);
        self.reserve_bytes(bytes)?;
        let pair = spsc_ring(name, depth, policy)?;
        self.link_count += 1;
        Ok(pair)
    }

    /// Allocates a bounded SPMC broadcast ring and accounts its size against the profile budget.
    ///
    /// # Errors
    /// Returns [`TileError::InvalidCapacity`], [`TileError::NoConsumers`], or
    /// [`TileError::MemoryBudgetExceeded`].
    pub fn add_spmc_link<T: Copy + Default + Send>(
        &mut self,
        name: &str,
        depth: usize,
        policy: LinkPolicy,
        consumers: usize,
    ) -> Result<(LinkTx<T>, Vec<LinkRx<T>>), TileError> {
        let bytes = ring_memory_bytes::<T>(depth);
        self.reserve_bytes(bytes)?;
        let pair = spmc_ring(name, depth, policy, consumers)?;
        self.link_count += 1;
        Ok(pair)
    }

    /// Registers a tile with its [`Placement`] and returns a [`TileWaker`] to attach to its input rings.
    ///
    /// # Errors
    /// Returns [`TileError::DuplicateTileName`] if another tile already registered the same name.
    pub fn add_tile<T: Tile>(&mut self, tile: T, placement: Placement) -> Result<Arc<TileWaker>, TileError> {
        let name = tile.name().to_owned();
        if !self.tile_names.insert(name.clone()) {
            return Err(TileError::DuplicateTileName { name });
        }
        let waker = Arc::new(TileWaker::new());
        let mut tile = Box::new(tile);
        tile.attach_waker(&waker);
        self.tiles.push(RegisteredTile {
            tile,
            placement,
            metrics: Arc::new(TileMetrics::new()),
            waker: Arc::clone(&waker),
        });
        Ok(waker)
    }

    /// Finalizes and validates the topology.
    ///
    /// # Errors
    /// Returns [`TileError::EmptyTopology`] when no tiles were added.
    pub fn build(self) -> Result<Topology, TileError> {
        if self.tiles.is_empty() {
            return Err(TileError::EmptyTopology);
        }

        let metric_entries = self
            .tiles
            .iter()
            .map(|entry| (entry.tile.name().to_owned(), Arc::clone(&entry.metrics)))
            .collect::<Vec<_>>();

        let summary = TopologySummary {
            profile: self.profile,
            allocated_bytes: self.allocated_bytes,
            slab_count: self.slab_owners.len(),
            link_count: self.link_count,
            tile_count: self.tiles.len(),
        };

        Ok(Topology {
            tiles: self.tiles,
            summary,
            metrics: MetricsRegistry {
                entries: Arc::new(metric_entries),
            },
        })
    }

    fn reserve_bytes(&mut self, bytes: usize) -> Result<(), TileError> {
        let required_bytes = self.allocated_bytes.saturating_add(bytes);
        let budget_bytes = self.profile.budget_bytes();
        if required_bytes > budget_bytes {
            return Err(TileError::MemoryBudgetExceeded {
                required_bytes,
                budget_bytes,
            });
        }
        self.allocated_bytes = required_bytes;
        Ok(())
    }
}
