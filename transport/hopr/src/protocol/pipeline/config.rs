//! Configuration structures for the HOPR packet processing pipeline.

use validator::{Validate, ValidationError, ValidationErrors};

fn default_ack_buffer_interval() -> std::time::Duration {
    std::time::Duration::from_millis(200)
}

fn default_ack_grouping_capacity() -> usize {
    5
}

fn default_ticket_ack_buffer_size() -> usize {
    50_000
}

fn default_ack_out_buffer_size() -> usize {
    50_000
}

/// Configuration for the acknowledgement processing pipeline.
#[derive(Debug, Copy, Clone, smart_default::SmartDefault, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct AcknowledgementPipelineConfig {
    /// Maximum interval to wait for per-peer acknowledgements before flushing a partial batch.
    ///
    /// Full batches of `MAX_ACKNOWLEDGEMENTS_BATCH_SIZE` (33) flush immediately without waiting;
    /// low-rate peers wait at most this interval before their partial batch flushes. A node's
    /// `ack_buffer_interval` controls outgoing acknowledgements it sends back to peers, whereas a
    /// receiver's `counter_flush_interval` controls its grace window for incoming acknowledgements
    /// (the two knobs govern opposite sides of a link rather than constraining each other on the
    /// same node).
    ///
    /// Default is 200 ms.
    #[default(default_ack_buffer_interval())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_ack_buffer_interval", with = "humantime_serde")
    )]
    pub ack_buffer_interval: std::time::Duration,
    /// Initial capacity for the number of peers with a buffered partial acknowledgement batch.
    ///
    /// It sizes both the per-peer map of buffered batches and the queue of their flush deadlines,
    /// avoiding reallocations when a node buffers partial batches for many peers at once. Each
    /// peer's batch `Vec` is pre-allocated separately to `MAX_ACKNOWLEDGEMENTS_BATCH_SIZE` (33).
    ///
    /// Default is 5.
    #[default(default_ack_grouping_capacity())]
    #[cfg_attr(feature = "serde", serde(default = "default_ack_grouping_capacity"))]
    pub ack_grouping_capacity: usize,
    /// Capacity of the `incoming_ack` MPSC channel carrying received acknowledgements
    /// to the ticket-ack processing pipeline.
    ///
    /// The previous hardcoded value of 1_000_000 pre-allocated ~MBs of ring buffer per node even
    /// though real-world throughput rarely saturates more than a few thousand entries. Let the
    /// 50 ms sink timeouts (`QUEUE_SEND_TIMEOUT`) propagate backpressure instead.
    ///
    /// The default is 50 000.
    #[default(default_ticket_ack_buffer_size())]
    #[cfg_attr(feature = "serde", serde(default = "default_ticket_ack_buffer_size"))]
    pub ticket_ack_buffer_size: usize,
    /// Capacity of the `outgoing_ack` MPSC channel carrying acknowledgements to be sent back
    /// to the previous hop.
    ///
    /// The default is 50 000. See [`ticket_ack_buffer_size`](Self::ticket_ack_buffer_size) for the
    /// rationale on why this is smaller than the original hardcoded 1_000_000.
    #[default(default_ack_out_buffer_size())]
    #[cfg_attr(feature = "serde", serde(default = "default_ack_out_buffer_size"))]
    pub ack_out_buffer_size: usize,
    /// Maximum concurrency when processing incoming (received) acknowledgements.
    ///
    /// `None` or `Some(0)` both fall back to a default of 10.
    pub ack_input_concurrency: Option<usize>,
    /// Maximum concurrency when processing outgoing (sent-back) acknowledgements.
    ///
    /// `None` or `Some(0)` both fall back to a default of 10.
    pub ack_output_concurrency: Option<usize>,
}

// Requires manual implementation due to https://github.com/Keats/validator/issues/285
impl Validate for AcknowledgementPipelineConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.ack_grouping_capacity == 0 {
            errors.add("ack_grouping_capacity", ValidationError::new("must be greater than 0"));
        }
        if self.ack_buffer_interval < std::time::Duration::from_millis(10) {
            errors.add("ack_buffer_interval", ValidationError::new("must be at least 10 ms"));
        }
        if self.ticket_ack_buffer_size == 0 {
            errors.add("ticket_ack_buffer_size", ValidationError::new("must be greater than 0"));
        }
        if self.ack_out_buffer_size == 0 {
            errors.add("ack_out_buffer_size", ValidationError::new("must be greater than 0"));
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

fn default_arbitration_enabled() -> bool {
    true
}
fn default_arbitration_occupancy_pct() -> u32 {
    75
}
fn default_arbitration_encode_reserve_pct() -> u32 {
    50
}

/// Arbitration of the shared Rayon pool, protecting the encode path (SPHINX wrap + SURB generation)
/// from decode floods (SPHINX peel — relay forwarding + exit termination).
///
/// The arbiter is asymmetric and occupancy-gated: only decode is ever throttled, and only when the
/// pool is genuinely saturated *and* encode work is present, so pure forwarding and unsaturated
/// nodes are untouched. Enforced inside `spawn_decode_blocking`
/// (see `hopr_utils::parallelize::cpu::configure_arbitration`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, smart_default::SmartDefault, Validate)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct PoolArbitrationConfig {
    /// When `false`, decode is never throttled (the pool is shared first-come-first-served).
    #[default(default_arbitration_enabled())]
    #[cfg_attr(feature = "serde", serde(default = "default_arbitration_enabled"))]
    pub enabled: bool,
    /// Pool occupancy (percent of threads actually running) at or above which decode admission may
    /// engage. Below it, decode is never throttled.
    #[default(default_arbitration_occupancy_pct())]
    #[validate(range(min = 1, max = 100))]
    #[cfg_attr(feature = "serde", serde(default = "default_arbitration_occupancy_pct"))]
    pub occupancy_pct: u32,
    /// Share of the pool (percent) that decode yields to encode when both contend under saturation.
    #[default(default_arbitration_encode_reserve_pct())]
    #[validate(range(min = 1, max = 100))]
    #[cfg_attr(feature = "serde", serde(default = "default_arbitration_encode_reserve_pct"))]
    pub encode_reserve_pct: u32,
}

impl PoolArbitrationConfig {
    /// Maps this flat (serde-friendly) config onto the pool arbiter's
    /// [`ArbitrationConfig`](hopr_utils::parallelize::cpu::ArbitrationConfig) enum, where the disabled
    /// state carries no tuning percentages.
    pub fn to_arbitration(&self) -> hopr_utils::parallelize::cpu::ArbitrationConfig {
        use hopr_utils::parallelize::cpu::ArbitrationConfig;
        if self.enabled {
            ArbitrationConfig::Enabled {
                occupancy_pct: self.occupancy_pct,
                encode_reserve_pct: self.encode_reserve_pct,
            }
        } else {
            ArbitrationConfig::Disabled
        }
    }
}

/// Memory budget profile for the tile-based Data Plane engine.
#[cfg(feature = "tile-pipeline")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum TileMemoryProfile {
    /// Lightweight edge client profile (4.5 MiB pre-allocated ceiling).
    Edge,
    /// Standard relay or exit node profile (48 MiB pre-allocated ceiling).
    #[default]
    Relay,
    /// High-throughput multi-core server profile (176 MiB pre-allocated ceiling).
    HighThroughput,
}

#[cfg(feature = "tile-pipeline")]
impl TileMemoryProfile {
    /// Converts this configuration variant into the corresponding [`hopr_tile::MemoryProfile`].
    #[must_use]
    pub const fn into_tile_profile(self) -> hopr_tile::MemoryProfile {
        match self {
            Self::Edge => hopr_tile::MemoryProfile::Edge,
            Self::Relay => hopr_tile::MemoryProfile::Relay,
            Self::HighThroughput => hopr_tile::MemoryProfile::HighThroughput,
        }
    }
}

/// Configuration for the opt-in tile-based Data Plane engine.
#[cfg(feature = "tile-pipeline")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TilePipelineConfig {
    /// Number of dedicated SPHINX decode tiles (`None` selects a role-aware default).
    #[cfg_attr(feature = "serde", serde(default))]
    pub decode_tiles: Option<usize>,
    /// Number of dedicated SPHINX encode tiles (`None` selects a role-aware default).
    #[cfg_attr(feature = "serde", serde(default))]
    pub encode_tiles: Option<usize>,
    /// Pre-allocated slab and ring memory budget profile.
    #[cfg_attr(feature = "serde", serde(default))]
    pub memory_profile: TileMemoryProfile,
    /// Pins dedicated decode and encode tile workers to OS threads via [`hopr_tile::ThreadedRunner`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub pin_cores: bool,
    /// Optional per-peer egress queue capacity in packets when Stage 3B fused mixer and egress is active.
    ///
    /// When `None`, `StreamProtocolConfig::per_peer_channel_capacity` is capped by a profile default
    /// (`256` for `Edge`, `1_024` for `Relay`, `2_048` for `HighThroughput`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub per_peer_egress_capacity: Option<usize>,
}

#[cfg(feature = "tile-pipeline")]
impl TilePipelineConfig {
    /// Resolves the per-peer egress queue capacity for fused Stage 3B egress.
    #[must_use]
    pub const fn resolved_per_peer_egress_capacity(&self, stream_capacity: usize) -> usize {
        if let Some(cap) = self.per_peer_egress_capacity {
            return if cap == 0 { 1 } else { cap };
        }
        let profile_cap = match self.memory_profile {
            TileMemoryProfile::Edge => 256,
            TileMemoryProfile::Relay => 1_024,
            TileMemoryProfile::HighThroughput => 2_048,
        };
        if stream_capacity < profile_cap {
            if stream_capacity == 0 { 1 } else { stream_capacity }
        } else {
            profile_cap
        }
    }
}

#[cfg(feature = "tile-pipeline")]
impl Validate for TilePipelineConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.decode_tiles == Some(0) {
            errors.add("decode_tiles", ValidationError::new("must be greater than 0"));
        }
        if self.encode_tiles == Some(0) {
            errors.add("encode_tiles", ValidationError::new("must be greater than 0"));
        }
        if self.per_peer_egress_capacity == Some(0) {
            errors.add(
                "per_peer_egress_capacity",
                ValidationError::new("must be greater than 0"),
            );
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

/// Selects the internal packet pipeline execution engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(rename_all = "snake_case"))]
pub enum PipelineEngine {
    /// Existing Tokio and Rayon packet pipeline (default).
    #[default]
    Legacy,
    /// Single-owner tile Data Plane with bounded rings and pre-allocated 4 KiB slabs.
    #[cfg(feature = "tile-pipeline")]
    Tile(TilePipelineConfig),
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for PipelineEngine {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PipelineEngineVisitor;

        impl<'de> serde::de::Visitor<'de> for PipelineEngineVisitor {
            type Value = PipelineEngine;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #[cfg(feature = "tile-pipeline")]
                {
                    f.write_str("\"legacy\", \"tile\", or a { tile: ... } mapping")
                }
                #[cfg(not(feature = "tile-pipeline"))]
                {
                    f.write_str("\"legacy\"")
                }
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "legacy" => Ok(PipelineEngine::Legacy),
                    #[cfg(feature = "tile-pipeline")]
                    "tile" => Ok(PipelineEngine::Tile(TilePipelineConfig::default())),
                    other => Err(E::unknown_variant(
                        other,
                        #[cfg(feature = "tile-pipeline")]
                        &["legacy", "tile"],
                        #[cfg(not(feature = "tile-pipeline"))]
                        &["legacy"],
                    )),
                }
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(serde::de::Error::invalid_length(0, &self));
                };
                let value = match key.as_str() {
                    "legacy" => {
                        let _: serde::de::IgnoredAny = map.next_value()?;
                        PipelineEngine::Legacy
                    }
                    #[cfg(feature = "tile-pipeline")]
                    "tile" => PipelineEngine::Tile(map.next_value::<TilePipelineConfig>()?),
                    other => {
                        return Err(serde::de::Error::unknown_variant(
                            other,
                            #[cfg(feature = "tile-pipeline")]
                            &["legacy", "tile"],
                            #[cfg(not(feature = "tile-pipeline"))]
                            &["legacy"],
                        ));
                    }
                };
                if let Some(extra) = map.next_key::<String>()? {
                    return Err(serde::de::Error::unknown_field(
                        &extra,
                        #[cfg(feature = "tile-pipeline")]
                        &["legacy", "tile"],
                        #[cfg(not(feature = "tile-pipeline"))]
                        &["legacy"],
                    ));
                }
                Ok(value)
            }
        }

        deserializer.deserialize_any(PipelineEngineVisitor)
    }
}

impl Validate for PipelineEngine {
    fn validate(&self) -> Result<(), ValidationErrors> {
        match self {
            Self::Legacy => Ok(()),
            #[cfg(feature = "tile-pipeline")]
            Self::Tile(cfg) => cfg.validate(),
        }
    }
}

/// Overall configuration of the input/output packet processing pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Validate)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct PacketPipelineConfig {
    /// Maximum concurrency (ready-queue depth) when processing outgoing packets (SPHINX encode).
    ///
    /// `None` or `Some(0)` both fall back to the CPU-derived default (`available_parallelism * 8`).
    pub output_concurrency: Option<usize>,
    /// Maximum concurrency (ready-queue depth) when processing incoming packets (SPHINX decode).
    ///
    /// `None` or `Some(0)` both fall back to the CPU-derived default (`available_parallelism * 8`).
    ///
    /// This is a queue depth feeding the shared Rayon pool, not a thread count, so it is derived
    /// from the CPU count and is independent of the (smaller) pool size — tying it to the pool
    /// collapsed decode to a near-serial rate on small hosts and halved relay forwarding throughput.
    pub input_concurrency: Option<usize>,
    /// How long routing resolution keeps waiting for a return path's SURBs before giving up on the
    /// packet.
    ///
    /// `None` falls back to the default of 6 s. `Some(0)` disables the wait entirely, dropping a
    /// return packet the first time its SURBs are missing.
    ///
    /// The right value trades two failures against each other. Too short loses data on a session
    /// whose SURB pool is only momentarily empty, which is why the wait exists at all. Too long holds
    /// the later packets of the same pseudonym behind a packet whose counterparty has gone away and
    /// never sends another SURB. Packets of other pseudonyms do not wait for it.
    ///
    /// **Set this if you know your session's frame timeout.** The default errs long, because a
    /// library cannot know it; a packet held past that timeout is discarded by the receiver anyway,
    /// so the wait is pure stall from then on. hoprd, whose sessions time frames out at 3 s,
    /// configures 1 s.
    #[cfg_attr(feature = "serde", serde(default, with = "humantime_serde"))]
    pub surb_resolution_wait: Option<std::time::Duration>,
    /// Configuration of the packet acknowledgement processing
    #[validate(nested)]
    pub ack_config: AcknowledgementPipelineConfig,
    /// Fair-share arbitration of the shared Rayon pool between encode and decode.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub arbitration: PoolArbitrationConfig,
    /// Internal packet pipeline execution engine.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub engine: PipelineEngine,
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    /// Everything this struct requires in a document, minus the wait under test.
    ///
    /// Only `surb_resolution_wait` carries `serde(default)`, so the surrounding fields have to be
    /// written out; `deny_unknown_fields` means the document must otherwise be exact.
    const REQUIRED_FIELDS: &str = "output_concurrency: null\ninput_concurrency: null\nack_config:\n  \
                                   ack_input_concurrency: null\n  ack_output_concurrency: null\n";

    fn parse(wait: Option<&str>) -> PacketPipelineConfig {
        let doc = match wait {
            Some(value) => format!("{REQUIRED_FIELDS}surb_resolution_wait: {value}\n"),
            None => REQUIRED_FIELDS.to_string(),
        };
        serde_saphyr::from_str(&doc).unwrap_or_else(|e| panic!("config must parse:\n{doc}\n{e}"))
    }

    /// The wait has to survive a config file, in the human-readable form the rest of this config
    /// uses. `Option<Duration>` through `humantime_serde` is easy to get wrong in a way that only
    /// shows up when someone's YAML is silently ignored.
    #[test]
    fn the_surb_resolution_wait_should_round_trip_through_yaml() {
        assert_eq!(
            Some(std::time::Duration::from_secs(2)),
            parse(Some("2s")).surb_resolution_wait,
            "a duration string must reach the field"
        );
        assert_eq!(
            None,
            parse(None).surb_resolution_wait,
            "an omitted wait must stay unset so the default applies"
        );
        assert_eq!(
            Some(std::time::Duration::ZERO),
            parse(Some("0s")).surb_resolution_wait,
            "zero must reach the code as zero, not as unset"
        );
    }

    /// The `SmartDefault` derive and the serde field defaults share the `default_arbitration_*` fns,
    /// so they can't diverge — pin the values the arbiter ships with, and that a default config
    /// validates (the percentages sit inside the `1..=100` range).
    #[test]
    fn pool_arbitration_config_defaults_are_enabled_75_50_and_valid() {
        let cfg = PoolArbitrationConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.occupancy_pct, 75);
        assert_eq!(cfg.encode_reserve_pct, 50);
        assert!(
            cfg.validate().is_ok(),
            "the default arbitration config must pass validation"
        );
    }

    /// `to_arbitration` maps the flat config onto the arbiter enum: enabled → `Enabled` with the
    /// percentages, disabled → `Disabled` (no percentages).
    #[test]
    fn pool_arbitration_config_maps_onto_the_arbiter_enum() {
        use hopr_utils::parallelize::cpu::ArbitrationConfig;
        let enabled = PoolArbitrationConfig {
            enabled: true,
            occupancy_pct: 80,
            encode_reserve_pct: 40,
        };
        assert_eq!(
            enabled.to_arbitration(),
            ArbitrationConfig::Enabled {
                occupancy_pct: 80,
                encode_reserve_pct: 40
            }
        );
        let disabled = PoolArbitrationConfig {
            enabled: false,
            ..PoolArbitrationConfig::default()
        };
        assert_eq!(disabled.to_arbitration(), ArbitrationConfig::Disabled);
    }

    #[test]
    fn ack_pipeline_config_default_interval_is_200ms_and_valid() {
        let cfg = AcknowledgementPipelineConfig::default();
        assert_eq!(std::time::Duration::from_millis(200), cfg.ack_buffer_interval);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn pipeline_engine_defaults_to_legacy_when_omitted_in_yaml() {
        let cfg = parse(None);
        assert_eq!(cfg.engine, PipelineEngine::Legacy);
        assert!(cfg.validate().is_ok());
    }

    #[cfg(feature = "tile-pipeline")]
    #[test]
    fn tile_pipeline_config_round_trips_yaml_and_rejects_zero_tile_counts() {
        let doc = format!(
            "{REQUIRED_FIELDS}engine:\n  tile:\n    decode_tiles: 2\n    encode_tiles: 1\n    memory_profile: edge\n    pin_cores: true\n    per_peer_egress_capacity: 64\n"
        );
        let parsed: PacketPipelineConfig =
            serde_saphyr::from_str(&doc).unwrap_or_else(|e| panic!("tile config must parse:\n{doc}\n{e}"));
        assert_eq!(
            parsed.engine,
            PipelineEngine::Tile(TilePipelineConfig {
                decode_tiles: Some(2),
                encode_tiles: Some(1),
                memory_profile: TileMemoryProfile::Edge,
                pin_cores: true,
                per_peer_egress_capacity: Some(64),
            })
        );
        assert!(parsed.validate().is_ok());

        let zero_decode = TilePipelineConfig {
            decode_tiles: Some(0),
            ..TilePipelineConfig::default()
        };
        assert!(zero_decode.validate().is_err());

        let zero_encode = TilePipelineConfig {
            encode_tiles: Some(0),
            ..TilePipelineConfig::default()
        };
        assert!(zero_encode.validate().is_err());

        let zero_egress = TilePipelineConfig {
            per_peer_egress_capacity: Some(0),
            ..TilePipelineConfig::default()
        };
        assert!(zero_egress.validate().is_err());

        assert_eq!(
            TilePipelineConfig::default().resolved_per_peer_egress_capacity(5_000),
            1_024
        );
        assert_eq!(TilePipelineConfig::default().resolved_per_peer_egress_capacity(64), 64);
        assert_eq!(
            TilePipelineConfig {
                per_peer_egress_capacity: Some(96),
                ..TilePipelineConfig::default()
            }
            .resolved_per_peer_egress_capacity(5_000),
            96
        );

        let bare_tile: PacketPipelineConfig = serde_saphyr::from_str(&format!("{REQUIRED_FIELDS}engine: tile\n"))
            .expect("bare tile engine shorthand must deserialize");
        assert_eq!(bare_tile.engine, PipelineEngine::Tile(TilePipelineConfig::default()));

        let round_trip_yaml = serde_saphyr::to_string(&parsed).expect("tile config must serialize to YAML");
        let reparsed: PacketPipelineConfig =
            serde_saphyr::from_str(&round_trip_yaml).expect("serialized tile config must round-trip");
        assert_eq!(reparsed.engine, parsed.engine);

        let invalid = serde_saphyr::from_str::<PacketPipelineConfig>(&format!("{REQUIRED_FIELDS}engine: unknown\n"));
        assert!(invalid.is_err(), "unknown engine variant must be rejected");
    }
}
