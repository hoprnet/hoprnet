//! Experimental tile-based HOPR Data Plane (`decode`, `encode`, `ack_out`, `mix`, per-peer egress)
//! and Stage 3A production [`crate::protocol::PacketPipelineBuilder`] integration.

mod bench_tiles;
mod engine;
mod registry;

pub use bench_tiles::{
    AckBatchMsg, AckOutTile, DecodeTile, EncodeRequest, EncodeTile, MixTile, PeerTable, PerPeerEgressTile,
    SharedTileWaker, TicketTile,
};
pub(crate) use engine::{FusedTileEgress, run_tile_packet_pipeline};
pub use registry::PeerRegistry;
