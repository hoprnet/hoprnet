//! Cache-line-aligned fragment descriptors exchanged across tile rings.

/// Sentinel slot index indicating a descriptor carries inline metadata only and no slab slot.
pub const NO_SLOT: u32 = u32::MAX;

/// Size in bytes of one fixed packet slot in a [`crate::SlabArena`].
///
/// Matches a single 4 KiB OS page and holds one full `HoprPacket::SIZE` (3,669 bytes)
/// plus 427 bytes of inline peer and framing metadata.
pub const SLOT_SIZE: usize = 4096;

/// Exact wire size in bytes of a HOPR packet (`422 + PAYLOAD_SIZE_INT` from `hopr-crypto-packet`).
pub const HOPR_PACKET_SIZE: usize = 3669;

/// Headroom bytes available inside each 4 KiB slab slot beyond [`HOPR_PACKET_SIZE`].
pub const SLOT_META_HEADROOM: usize = SLOT_SIZE - HOPR_PACKET_SIZE;

/// Identifies which producer tile owns a [`crate::SlabArena`].
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SlabOwnerId(pub u16);

/// Kind tag carried in [`FragDesc::flags`].
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FragKind {
    /// Unclassified or raw inbound wire packet.
    #[default]
    RawWire = 0,
    /// Relayed HOPR packet peeled for the next hop.
    Forward = 1,
    /// Final packet destined for the local node.
    Final = 2,
    /// Outgoing or incoming acknowledgement batch.
    AckBatch = 3,
    /// Single 32-byte Proof-of-Relay half-key carried inline in [`FragDesc::meta`].
    HalfKey = 4,
    /// Probing or cover-traffic packet.
    ProbeOrCover = 5,
    /// Control-plane or chain-diff message.
    Control = 6,
}

impl FragKind {
    /// Converts a raw `u16` flag value into a [`FragKind`], returning `None` if unknown.
    #[must_use]
    pub const fn from_u16(value: u16) -> Option<Self> {
        match value {
            0 => Some(Self::RawWire),
            1 => Some(Self::Forward),
            2 => Some(Self::Final),
            3 => Some(Self::AckBatch),
            4 => Some(Self::HalfKey),
            5 => Some(Self::ProbeOrCover),
            6 => Some(Self::Control),
            _ => None,
        }
    }
}

/// Fixed 64-byte metadata descriptor passed through [`crate::spsc_ring`] and [`crate::spmc_ring`].
///
/// Uses a flat `#[repr(C, align(64))]` layout with numeric slot indices and zero pointers so
/// descriptors can move unchanged across in-process rings or future shared-memory IPC rings.
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragDesc {
    /// Monotonic sequence number assigned by the producing ring on publish.
    pub seq: u64,
    /// Monotonic timestamp in nanoseconds recorded when the fragment entered the system.
    pub ts_ns: u64,
    /// Identifier of the producer slab that owns [`Self::slot_idx`].
    pub slab_owner: u16,
    /// Packet kind tag (see [`FragKind`]).
    pub flags: u16,
    /// Slot index inside the owner's slab, or [`NO_SLOT`] when the payload sits inline in [`Self::meta`].
    pub slot_idx: u32,
    /// Active payload length in bytes inside the referenced slab slot (at most [`SLOT_SIZE`]).
    pub len: u16,
    /// Hash of `SessionId` or pseudonym used to preserve per-session order across parallel tiles.
    pub shard_key: u16,
    /// Compact index into the node's local peer table.
    pub peer_idx: u32,
    /// Inline metadata payload, large enough for a 32-byte Proof-of-Relay half-key or control id.
    pub meta: [u8; 32],
}

impl Default for FragDesc {
    fn default() -> Self {
        Self {
            seq: 0,
            ts_ns: 0,
            slab_owner: 0,
            flags: FragKind::RawWire as u16,
            slot_idx: NO_SLOT,
            len: 0,
            shard_key: 0,
            peer_idx: 0,
            meta: [0; 32],
        }
    }
}

impl FragDesc {
    /// Creates a descriptor referencing a slot in `slab_owner`'s slab.
    #[must_use]
    pub const fn with_slot(slab_owner: SlabOwnerId, slot_idx: u32, len: u16, kind: FragKind, ts_ns: u64) -> Self {
        Self {
            seq: 0,
            ts_ns,
            slab_owner: slab_owner.0,
            flags: kind as u16,
            slot_idx,
            len,
            shard_key: 0,
            peer_idx: 0,
            meta: [0; 32],
        }
    }

    /// Creates an inline-only descriptor with [`NO_SLOT`] and a 32-byte payload.
    #[must_use]
    pub const fn inline(kind: FragKind, ts_ns: u64, peer_idx: u32, meta: [u8; 32]) -> Self {
        Self {
            seq: 0,
            ts_ns,
            slab_owner: 0,
            flags: kind as u16,
            slot_idx: NO_SLOT,
            len: 0,
            shard_key: 0,
            peer_idx,
            meta,
        }
    }

    /// Returns `true` when this descriptor references a slab slot.
    #[must_use]
    pub const fn has_slot(&self) -> bool {
        self.slot_idx != NO_SLOT
    }

    /// Returns the parsed [`FragKind`] carried in [`Self::flags`].
    #[must_use]
    pub const fn kind(&self) -> Option<FragKind> {
        FragKind::from_u16(self.flags)
    }

    /// Returns the owning [`SlabOwnerId`].
    #[must_use]
    pub const fn owner(&self) -> SlabOwnerId {
        SlabOwnerId(self.slab_owner)
    }
}

const _: () = {
    assert!(std::mem::size_of::<FragDesc>() == 64);
    assert!(std::mem::align_of::<FragDesc>() == 64);
    assert!(HOPR_PACKET_SIZE <= SLOT_SIZE);
};
