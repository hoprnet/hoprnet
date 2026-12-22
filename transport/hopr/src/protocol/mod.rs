//! Collection of objects and functionality allowing building of p2p or stream protocols for the higher business logic
//! layers.
//!
//! ## Contents
//!
//! Supported protocol configurations:
//!
//! - `mix`
//! - `ack`
//! - `heartbeat`

/// Coder and decoder for the transport binary protocol layer
mod codec;

pub mod ack_silence;

/// Per-peer protocol conformance counters.
pub mod counters;

/// Errors produced by the crate.
pub mod errors;

// protocols
/// `heartbeat` p2p protocol
pub mod heartbeat;

/// Judges forward relayers from the Exit's receipts.
pub mod forward_receipts;

/// Packet pipeline for the HOPR protocol.
mod pipeline;
/// Stream processing utilities
pub mod stream;
/// Experimental tile-based Data Plane pipeline (Phase 2).
#[cfg(feature = "tile-pipeline")]
pub mod tile_pipeline;

/// A bounded map of minted SURBs that evicts a random record when full.
#[cfg(feature = "testing")]
pub mod surb_map;
#[cfg(not(feature = "testing"))]
pub(crate) mod surb_map;

/// Records SURB round-trips as network graph edge telemetry.
pub mod surb_telemetry;

pub use counters::{PeerProtocolCounterRegistry, PeerProtocolCounters};
pub use pipeline::{
    AcknowledgementPipelineConfig, NodeType, NopExitAcknowledgementShareProcessor, PacketPipelineBuilder,
    PacketPipelineConfig, PacketPipelineProcesses, PipelineEngine, PoolArbitrationConfig, Unset,
};
#[cfg(feature = "tile-pipeline")]
pub use pipeline::{TileMemoryProfile, TilePipelineConfig};

const HOPR_PACKET_SIZE: usize = hopr_crypto_packet::prelude::HoprPacket::SIZE;

pub type HoprBinaryCodec = codec::FixedLengthCodec<HOPR_PACKET_SIZE>;
// The larger fixed-size packets cannot be decoded by peers using the previous wire format.
// Version 1.2.0 uses generation-tagged SURBs with the previous packet payload size.
pub const CURRENT_HOPR_MSG_PROTOCOL: &str = "/hopr/mix/1.3.0";
