use std::{
    fmt::{Display, Formatter},
    net::ToSocketAddrs,
    num::ParseIntError,
    str::FromStr,
    time::Duration,
};

use hopr_api::Multiaddr;
pub use hopr_protocol_hopr::{
    HoprCodecConfig, HoprUnacknowledgedTicketProcessorConfig, ReplayFilterConfig, SurbPopOrder, SurbStoreConfig,
};
use hopr_protocol_pix::SsaReconstructorConfig;
pub use hopr_transport_mixer::config::MixerConfig;
pub use hopr_transport_probe::config::ProbeConfig;
use hopr_transport_session::{
    DEFAULT_MAX_SSAS_PER_SSA_REQUEST, DEFAULT_PIX_POLYS_PER_SSA, DEFAULT_PIX_SHARES_PER_POLY, IncomingSessionPixConfig,
    MAX_ASSUMED_SESSION_PACKET_RATE, MIN_BALANCER_SAMPLING_INTERVAL, MIN_REFUSAL_REPLY_REFILL_PERIOD,
    MIN_SURB_BUFFER_DURATION, RefusalReplyBudget,
};
use proc_macro_regex::regex;
use validator::{Validate, ValidationError, ValidationErrors};

use crate::{errors::HoprTransportError, protocol::PacketPipelineConfig};

const DEFAULT_COUNTER_FLUSH_INTERVAL: Duration = Duration::from_secs(15);

const DEFAULT_PER_PEER_CHANNEL_CAPACITY: usize = 5_000;
const DEFAULT_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_FRAME_WRITER_BACKPRESSURE_BYTES: usize = 131_072;
const DEFAULT_EGRESS_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_EGRESS_COALESCE_DELAY: Duration = Duration::from_millis(8);
const DEFAULT_EGRESS_COALESCE_MAX_PACKETS: usize = 4;

/// Minimum accepted value for [`StreamProtocolConfig::stream_open_timeout`].
pub const MIN_STREAM_OPEN_TIMEOUT: Duration = Duration::from_millis(1);

/// Minimum accepted value for [`StreamProtocolConfig::egress_backpressure_timeout`].
pub const MIN_EGRESS_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(1);

/// Maximum accepted value for [`StreamProtocolConfig::egress_coalesce_delay`].
pub const MAX_EGRESS_COALESCE_DELAY: Duration = Duration::from_millis(100);

fn default_per_peer_channel_capacity() -> usize {
    DEFAULT_PER_PEER_CHANNEL_CAPACITY
}

fn default_stream_open_timeout() -> Duration {
    DEFAULT_STREAM_OPEN_TIMEOUT
}

fn default_frame_writer_backpressure_bytes() -> usize {
    DEFAULT_FRAME_WRITER_BACKPRESSURE_BYTES
}

#[inline]
fn default_egress_backpressure_timeout() -> Duration {
    DEFAULT_EGRESS_BACKPRESSURE_TIMEOUT
}

#[inline]
fn default_egress_coalesce_delay() -> Duration {
    DEFAULT_EGRESS_COALESCE_DELAY
}

#[inline]
fn default_egress_coalesce_max_packets() -> usize {
    DEFAULT_EGRESS_COALESCE_MAX_PACKETS
}

fn validate_stream_open_timeout(value: &Duration) -> Result<(), ValidationError> {
    if MIN_STREAM_OPEN_TIMEOUT <= *value {
        Ok(())
    } else {
        Err(ValidationError::new("stream open timeout must be at least 1 ms"))
    }
}

fn validate_egress_backpressure_timeout(value: &Duration) -> Result<(), ValidationError> {
    if MIN_EGRESS_BACKPRESSURE_TIMEOUT <= *value {
        Ok(())
    } else {
        // A zero (or sub-millisecond) timeout would make every full channel fall straight into
        // drop-newest, silently defeating the backpressure feature — reject it at config time.
        Err(ValidationError::new(
            "egress backpressure timeout must be at least 1 ms",
        ))
    }
}

fn validate_egress_coalesce_delay(value: &Duration) -> Result<(), ValidationError> {
    if *value <= MAX_EGRESS_COALESCE_DELAY {
        Ok(())
    } else {
        Err(ValidationError::new("egress coalesce delay must be at most 100 ms"))
    }
}

/// Configuration of the per-peer egress stream layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct StreamProtocolConfig {
    /// Capacity of the per-peer egress channel (in packets).
    ///
    /// The egress drain enqueues each outgoing packet via `try_send`. When the
    /// channel is full the behaviour depends on the stream state: while the stream
    /// is still opening it drops the newest packet (a slow open for one peer must
    /// not head-of-line-block others); once the stream is open and its write pump
    /// is draining, it instead applies bounded backpressure — waiting up to
    /// `EGRESS_BACKPRESSURE_TIMEOUT` for space so wire-rate backpressure propagates
    /// upstream — and only drops the newest packet if the peer stays full past that
    /// timeout. The channel absorbs bursts while a stream is being opened; once open
    /// the write pump continuously drains it, so it stays near-empty under normal load.
    ///
    /// Sized to absorb a typical SURB pre-fill burst (default SurbBalancer:
    /// target 7 000 / max 5 000/s).
    ///
    /// When the per-peer channel is full, the egress drain drops the newest
    /// packet (drop-newest) for both open and still-opening streams. The mixer's
    /// hard capacity bound (`MixerConfig::capacity`) provides the upstream
    /// backpressure layer, so this drop is a rate-limiting measure that prevents
    /// one congested peer from head-of-line-blocking the shared drain loop.
    ///
    /// Defaults to 5 000.
    #[validate(range(min = 1))]
    #[default(default_per_peer_channel_capacity())]
    #[cfg_attr(feature = "serde", serde(default = "default_per_peer_channel_capacity"))]
    pub per_peer_channel_capacity: usize,

    /// Timeout for the `NetworkStreamControl::open` call when opening a new
    /// outgoing stream to a peer.
    ///
    /// A timeout is mandatory: without it a permanently-unreachable peer would park
    /// the opener task indefinitely. When the open attempt fails or times out the
    /// buffered packets for that peer are dropped and a debug-level log entry is
    /// emitted. The cache entry is then invalidated so the next send triggers a
    /// fresh open attempt.
    ///
    /// Must be at least 1 ms. Defaults to 2 seconds.
    #[validate(custom(function = "validate_stream_open_timeout"))]
    #[default(default_stream_open_timeout())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_stream_open_timeout", with = "humantime_serde")
    )]
    pub stream_open_timeout: Duration,

    /// Pending-write-buffer byte threshold on the framed writer before a flush is forced.
    ///
    /// A value of `1` flushes on every encoded frame (one syscall per message) and also caps the
    /// per-peer egress coalescing target byte threshold (`min(frame_writer_backpressure_bytes,
    /// egress_coalesce_max_packets × HOPR_PACKET_SIZE)`).
    /// Larger values coalesce adjacent frames into a single quinn write call,
    /// reducing connection-mutex acquisitions, driver wake-ups, and reverse QUIC ACKs on the hot
    /// path.
    ///
    /// Defaults to 131 072 bytes (128 KiB).
    #[validate(range(min = 1))]
    #[default(default_frame_writer_backpressure_bytes())]
    #[cfg_attr(feature = "serde", serde(default = "default_frame_writer_backpressure_bytes"))]
    pub frame_writer_backpressure_bytes: usize,

    /// Write-pump stall timeout for a per-peer egress channel.
    ///
    /// If the pump feeding a peer's QUIC stream makes no write progress for this long (the remote
    /// stopped reading, parking quinn's `poll_write` forever), the pump fails and its cache entry
    /// is evicted so the next send reopens the stream rather than parking the shared drain loop.
    /// This prevents one stalled peer from head-of-line-blocking other peers indefinitely.
    /// Previously this timeout also governed an inline backpressure wait in the shared egress
    /// drain (replaced by drop-newest at the egress, with upstream backpressure from the mixer's
    /// hard capacity bound).
    ///
    /// Defaults to 2 seconds. Must be at least 1 ms.
    #[validate(custom(function = "validate_egress_backpressure_timeout"))]
    #[default(default_egress_backpressure_timeout())]
    #[cfg_attr(feature = "serde", serde(default = "default_egress_backpressure_timeout"))]
    pub egress_backpressure_timeout: Duration,

    /// Maximum coalesce wait for bursting per-peer egress HOPR packets before flushing into QUIC.
    ///
    /// Only engages when a peer is actively bursting (a previous packet arrived within
    /// `egress_coalesce_delay`), so probes and sparse traffic flush immediately with zero
    /// added latency. Set to `Duration::ZERO` to disable coalescing completely. Must be at most
    /// [`MAX_EGRESS_COALESCE_DELAY`] (100 ms).
    ///
    /// Defaults to 8 ms.
    #[validate(custom(function = "validate_egress_coalesce_delay"))]
    #[default(default_egress_coalesce_delay())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_egress_coalesce_delay", with = "humantime_serde")
    )]
    pub egress_coalesce_delay: Duration,

    /// Maximum number of HOPR packets coalesced into a single QUIC write batch before flushing.
    ///
    /// Caps the byte threshold for per-peer egress coalescing to
    /// `min(frame_writer_backpressure_bytes, egress_coalesce_max_packets × HOPR_PACKET_SIZE)`.
    /// Setting this to `1` flushes every packet immediately. Must be at least `1`.
    ///
    /// Defaults to `4` (4 × 3,669 B ≈ 10 full 1,452 B QUIC 1-RTT datagrams).
    #[validate(range(min = 1))]
    #[default(default_egress_coalesce_max_packets())]
    #[cfg_attr(feature = "serde", serde(default = "default_egress_coalesce_max_packets"))]
    pub egress_coalesce_max_packets: usize,
}

impl StreamProtocolConfig {
    /// Byte threshold for per-peer egress coalescing, capped by `frame_writer_backpressure_bytes`.
    pub(crate) fn egress_coalesce_target_bytes(&self, packet_size: usize) -> usize {
        self.frame_writer_backpressure_bytes
            .min(self.egress_coalesce_max_packets.saturating_mul(packet_size))
    }
}

fn default_counter_flush_interval() -> Duration {
    DEFAULT_COUNTER_FLUSH_INTERVAL
}

/// How often SURB round-trip counts reach the network graph.
///
/// Much shorter than the protocol counter flush, which is the same order as the recovery window
/// this signal exists to shorten -- evidence about a dead relayer sitting unreported for 15 s would
/// defeat the point. Still well inside the graph's own bucket width, so batching adds no
/// distortion while cutting graph write locks by orders of magnitude.
const DEFAULT_SURB_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

fn default_surb_flush_interval() -> Duration {
    DEFAULT_SURB_FLUSH_INTERVAL
}

/// Simulated per-packet transit latency inserted between the mixer and the wire.
///
/// When set on a node's config, every packet emitted by the mixer is held for a
/// Gaussian-jittered delay before being forwarded to the transport layer.  The delay
/// is **FIFO** (packets are never reordered): the release deadline is `max(prev_deadline,
/// now) + sample`, so back-to-back bursts accumulate a monotonically non-decreasing
/// offset rather than reordering.
///
/// **Intended for testing only** — simulates WAN-link transit latency (e.g. ~50 ms) in
/// a local cluster.  Defaults to `None` (disabled; zero production overhead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TransitLatencyConfig {
    /// Mean transit latency per packet.
    #[default(Duration::from_millis(50))]
    #[cfg_attr(feature = "serde", serde(with = "humantime_serde"))]
    pub mean: Duration,
    /// Standard deviation of the transit latency.
    ///
    /// Set to zero for a deterministic (fixed) delay equal to `mean`.
    #[default(Duration::from_millis(5))]
    #[cfg_attr(feature = "serde", serde(with = "humantime_serde"))]
    pub std_dev: Duration,
}

const DEFAULT_RETURN_RELAYER_SILENCE_TICK: Duration = Duration::from_millis(250);
const DEFAULT_RETURN_RELAYER_SILENCE_AFTER: Duration = Duration::from_secs(2);
const DEFAULT_RETURN_RELAYER_ACK_GRACE: Duration = Duration::from_millis(500);
const DEFAULT_RETURN_RELAYER_MIN_UNACKED: u32 = 16;
const DEFAULT_RETURN_RELAYER_PROBE_BACKOFF_INITIAL: Duration = Duration::from_secs(2);
const DEFAULT_RETURN_RELAYER_PROBE_BACKOFF_MAX: Duration = Duration::from_secs(25);
const DEFAULT_RETURN_RELAYER_SET_ASIDE_MAX: Duration = Duration::from_secs(600);
const DEFAULT_RETURN_RELAYER_COOLDOWN: Duration = Duration::from_secs(30);

/// Bounds of [`ReturnRelayerSilenceConfig::probe_backoff_initial`], [`ReturnRelayerSilenceConfig::probe_backoff_max`]
/// and [`ReturnRelayerSilenceConfig::cooldown`].
pub const MIN_RETURN_RELAYER_PROBE_BACKOFF: Duration = Duration::from_millis(100);
/// Upper bound of the same.
pub const MAX_RETURN_RELAYER_PROBE_AND_COOLDOWN: Duration = Duration::from_secs(600);
/// Upper bound of [`ReturnRelayerSilenceConfig::set_aside_max`].
pub const MAX_RETURN_RELAYER_SET_ASIDE_MAX: Duration = Duration::from_secs(24 * 3600);

/// Bounds of [`ReturnRelayerSilenceConfig::tick`].
pub const MIN_RETURN_RELAYER_SILENCE_TICK: Duration = Duration::from_millis(10);
/// Bounds of [`ReturnRelayerSilenceConfig::tick`].
pub const MAX_RETURN_RELAYER_SILENCE_TICK: Duration = Duration::from_secs(5);
/// Bounds of [`ReturnRelayerSilenceConfig::silence_after`].
///
/// The ceiling of the range is the longest a dead relayer may go unnoticed.
pub const MIN_RETURN_RELAYER_SILENCE_AFTER: Duration = Duration::from_millis(100);
/// Bounds of [`ReturnRelayerSilenceConfig::silence_after`].
pub const MAX_RETURN_RELAYER_SILENCE_AFTER: Duration = Duration::from_secs(60);

fn default_return_relayer_silence_tick() -> Duration {
    DEFAULT_RETURN_RELAYER_SILENCE_TICK
}

fn default_return_relayer_silence_after() -> Duration {
    DEFAULT_RETURN_RELAYER_SILENCE_AFTER
}

fn default_return_relayer_ack_grace() -> Duration {
    DEFAULT_RETURN_RELAYER_ACK_GRACE
}

fn default_return_relayer_min_unacked() -> u32 {
    DEFAULT_RETURN_RELAYER_MIN_UNACKED
}

/// Default of [`ReturnRelayerSilenceConfig::hold`].
pub const DEFAULT_RETURN_RELAYER_HOLD: Duration = Duration::from_secs(10);

/// Upper bound of [`ReturnRelayerSilenceConfig::hold`]. The Entry cannot see the Exit's hold, so it treats a relayer
/// that is still named this long after the first notice as given up for good, and the smaller the bound, the sooner a
/// cover is final and the less a lost notice can do; no measurement supports a hold beyond 10 s.
pub const MAX_RETURN_RELAYER_HOLD: Duration = Duration::from_secs(15);

fn default_return_relayer_hold() -> Duration {
    DEFAULT_RETURN_RELAYER_HOLD
}

fn validate_return_relayer_hold(value: &Duration) -> Result<(), ValidationError> {
    if *value <= MAX_RETURN_RELAYER_HOLD {
        Ok(())
    } else {
        Err(ValidationError::new("hold must be at most 15 s"))
    }
}

/// Default of [`ReturnRelayerSilenceConfig::notice_wait`].
pub const DEFAULT_RETURN_RELAYER_NOTICE_WAIT: Duration = Duration::from_secs(3);

/// Upper bound of [`ReturnRelayerSilenceConfig::notice_wait`].
pub const MAX_RETURN_RELAYER_NOTICE_WAIT: Duration = Duration::from_secs(10);

fn default_return_relayer_notice_wait() -> Duration {
    DEFAULT_RETURN_RELAYER_NOTICE_WAIT
}

fn validate_return_relayer_notice_wait(value: &Duration) -> Result<(), ValidationError> {
    if *value <= MAX_RETURN_RELAYER_NOTICE_WAIT {
        Ok(())
    } else {
        Err(ValidationError::new("notice_wait must be at most 10 s"))
    }
}

fn default_return_relayer_set_aside() -> bool {
    true
}

fn default_return_relayer_probe_backoff_initial() -> Duration {
    DEFAULT_RETURN_RELAYER_PROBE_BACKOFF_INITIAL
}

fn default_return_relayer_probe_backoff_max() -> Duration {
    DEFAULT_RETURN_RELAYER_PROBE_BACKOFF_MAX
}

fn default_return_relayer_set_aside_max() -> Duration {
    DEFAULT_RETURN_RELAYER_SET_ASIDE_MAX
}

fn validate_return_relayer_set_aside_max(value: &Duration) -> Result<(), ValidationError> {
    if (MIN_RETURN_RELAYER_PROBE_BACKOFF..=MAX_RETURN_RELAYER_SET_ASIDE_MAX).contains(value) {
        Ok(())
    } else {
        Err(ValidationError::new("set_aside_max must be between 100 ms and 24 h"))
    }
}

fn default_return_relayer_cooldown() -> Duration {
    DEFAULT_RETURN_RELAYER_COOLDOWN
}

fn validate_return_relayer_probe_or_cooldown(value: &Duration) -> Result<(), ValidationError> {
    if (MIN_RETURN_RELAYER_PROBE_BACKOFF..=MAX_RETURN_RELAYER_PROBE_AND_COOLDOWN).contains(value) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "probe back-offs and the cooldown must be between 100 ms and 10 min",
        ))
    }
}

fn validate_return_relayer_silence_tick(value: &Duration) -> Result<(), ValidationError> {
    if (MIN_RETURN_RELAYER_SILENCE_TICK..=MAX_RETURN_RELAYER_SILENCE_TICK).contains(value) {
        Ok(())
    } else {
        Err(ValidationError::new("silence tick must be between 10 ms and 5 s"))
    }
}

fn validate_return_relayer_silence_after(value: &Duration) -> Result<(), ValidationError> {
    if (MIN_RETURN_RELAYER_SILENCE_AFTER..=MAX_RETURN_RELAYER_SILENCE_AFTER).contains(value) {
        Ok(())
    } else {
        Err(ValidationError::new("silence_after must be between 100 ms and 60 s"))
    }
}

/// Most ticks `ack_grace` may span; it bounds the per-peer history the judge keeps.
pub const MAX_RETURN_RELAYER_SILENCE_SAMPLES: u32 = 1000;

/// A grace at or above `silence_after` would leave the window of sent packets empty, a grace below
/// one tick would mean "acknowledged at this very tick" for corroboration and fail intermittently
/// for healthy peers, a tick above `silence_after` could not notice a silence before it was twice as long, and more
/// than 1000 ticks per `ack_grace` would make the history of a peer too long (it spans the grace).
fn validate_return_relayer_silence_ordering(cfg: &ReturnRelayerSilenceConfig) -> Result<(), ValidationError> {
    if cfg.ack_grace >= cfg.silence_after {
        return Err(ValidationError::new("ack_grace must be shorter than silence_after"));
    }
    if cfg.ack_grace < cfg.tick {
        return Err(ValidationError::new("ack_grace must be at least one tick"));
    }
    if cfg.tick > cfg.silence_after {
        return Err(ValidationError::new("tick must not exceed silence_after"));
    }
    if cfg.tick.saturating_mul(MAX_RETURN_RELAYER_SILENCE_SAMPLES) < cfg.ack_grace {
        return Err(ValidationError::new("ack_grace must not exceed 1000 ticks"));
    }
    if cfg.probe_backoff_max < cfg.probe_backoff_initial {
        return Err(ValidationError::new(
            "probe_backoff_max must not be shorter than probe_backoff_initial",
        ));
    }
    if cfg.set_aside_max < cfg.probe_backoff_max {
        return Err(ValidationError::new(
            "set_aside_max must not be shorter than probe_backoff_max",
        ));
    }
    // An expiry returns the SURBs that are still held (the relayer never answered); a hold that is not over before the
    // set-aside expires would be given up by the expiry's reinstatement, not by the give-up.
    if cfg.hold >= cfg.set_aside_max {
        return Err(ValidationError::new("hold must be shorter than set_aside_max"));
    }
    // A set-aside peer is held by the judge, which does not drop it as idle, so this is no matter of
    // correctness. It keeps the margin that makes the probes the judge's evidence of life even if it did not:
    // each ping moves the peer's sent total, and two probes, one of them skipped, plus one more initial wait must
    // fit in the idle retention.
    if cfg.set_aside
        && cfg
            .probe_backoff_max
            .saturating_mul(2)
            .saturating_add(cfg.probe_backoff_initial)
            > crate::protocol::ack_silence::idle_retention(cfg)
    {
        return Err(ValidationError::new(
            "2 * probe_backoff_max + probe_backoff_initial must not exceed the judge's idle retention, max(60 s, 3 * \
             silence_after)",
        ));
    }
    Ok(())
}

/// Detector for next hops that stop acknowledging the packets this node sends them.
///
/// A node that replies through SURBs can only tell that a return relayer has died by the lack of
/// acknowledgments. The detector watches the per-peer totals of the protocol counters on every node
/// role. With `set_aside` it acts on its verdicts at the replying node: it stops spending SURBs through a
/// silent peer as a first return relayer, keeps the ones it holds aside for `hold` and drops them when the hold runs
/// out, and takes the peer back once it is answering again.
/// Without it, it only reports (shadow mode): it logs and counts its verdicts and acts on nothing.
///
/// An operational fact. A relayer that comes back after its SURBs were dropped stays set aside until a probe to it is
/// acknowledged, which is up to `probe_backoff_max` away (25 s by default), and for twice `silence_after` from then;
/// during that time the SURBs through it that reach the head of a ring are discarded, and the share a SURB carries
/// goes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
#[validate(schema(function = "validate_return_relayer_silence_ordering", skip_on_field_errors = true))]
pub struct ReturnRelayerSilenceConfig {
    /// Whether the detector runs.
    ///
    /// Defaults to true.
    #[default(true)]
    pub enabled: bool,

    /// How often the totals are sampled and judged.
    ///
    /// It is the resolution of every duration the detector reports, and the delay of a verdict
    /// beyond `silence_after`. Between 10 ms and 5 s, not above `silence_after`, and at least a
    /// thousandth of `ack_grace`. Defaults to 250 ms.
    #[default(default_return_relayer_silence_tick())]
    #[validate(custom(function = "validate_return_relayer_silence_tick"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_silence_tick", with = "humantime_serde")
    )]
    pub tick: Duration,

    /// How long, counted from its first unanswered packet, a peer must go without any acknowledgment while
    /// others are acknowledging, to be judged silent: the corroborated time of its loaded gap (at least
    /// `min_unacked` packets in it, and sending observed in its second half), the same that makes the judge's
    /// `GapCrossed` event at this length.
    ///
    /// It has to outlast the relayer's ack buffering and the mixer delay, and the lag a cold burst
    /// shows (hoprnet#8484), or a slow peer reads as a dead one. Between 100 ms and 60 s. Defaults
    /// to 2 s.
    #[default(default_return_relayer_silence_after())]
    #[validate(custom(function = "validate_return_relayer_silence_after"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_silence_after", with = "humantime_serde")
    )]
    pub silence_after: Duration,

    /// How long a packet is given to be acknowledged before it counts against its next hop.
    ///
    /// It has two roles. It is the grace of the loaded gap: packets sent within it of now are
    /// not evidence yet. And it is the freshness window of corroboration: a peer counts as
    /// vouching for the network only if an acknowledgment from it was seen at most this long
    /// ago (plus half a tick, against timer jitter). Must be at least one `tick` and shorter than
    /// `silence_after`. Defaults to 500 ms.
    #[default(default_return_relayer_ack_grace())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_ack_grace", with = "humantime_serde")
    )]
    pub ack_grace: Duration,

    /// Packets that must have been sent to a peer in its unanswered gap, at least `ack_grace` ago, for its
    /// silence to count. The gap must also have been sent to in its second half (from `silence_after / 2` past its
    /// start, at least `ack_grace` ago): an isolated burst, with nothing after it, is not judged.
    ///
    /// Without traffic a quiet peer is just idle; a peer that gets few packets is judged on the few. Between 1 and
    /// 100,000. Defaults to 16.
    #[default(default_return_relayer_min_unacked())]
    #[validate(range(min = 1, max = 100_000))]
    #[cfg_attr(feature = "serde", serde(default = "default_return_relayer_min_unacked"))]
    pub min_unacked: u32,

    /// Whether a peer judged silent is set aside as the first relayer of return paths (see
    /// [`SurbStore::set_aside_relayer`](hopr_protocol_hopr::SurbStore::set_aside_relayer)).
    ///
    /// When false the detector stays in shadow mode: it logs and counts and acts on nothing. Defaults to true.
    #[default(default_return_relayer_set_aside())]
    #[cfg_attr(feature = "serde", serde(default = "default_return_relayer_set_aside"))]
    pub set_aside: bool,

    /// How long after a relayer is set aside the first probe ping is queued to it.
    ///
    /// A set-aside relayer is spent no SURBs, so it would never be seen answering again; the probe is a ping,
    /// an ordinary zero-hop packet to it that carries no Session data and spends no SURB, and the relayer's
    /// acknowledgments of it are what the judge counts: it reinstates the relayer once they make it a witness again
    /// (see `hold`). While the relayer is held, and for `2 * silence_after` plus a second after an answer of it,
    /// probes go out every second; otherwise every probe doubles the wait up to `probe_backoff_max`. A ping that
    /// could not be sent is retried at the next tick and does not advance the schedule.
    /// Between 100 ms and 10 min. Defaults to 2 s.
    #[default(default_return_relayer_probe_backoff_initial())]
    #[validate(custom(function = "validate_return_relayer_probe_or_cooldown"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_probe_backoff_initial", with = "humantime_serde")
    )]
    pub probe_backoff_initial: Duration,

    /// The longest wait between two probes of a set-aside relayer.
    ///
    /// Not shorter than `probe_backoff_initial`, and with `set_aside` on, `2 * probe_backoff_max +
    /// probe_backoff_initial` must not exceed the judge's idle retention, max(60 s, 3 * `silence_after`). A set-aside
    /// peer is held by the judge and not dropped as idle, but the probes are also what keep its totals moving: this
    /// margin lets one probe be skipped and the next still arrive before the retention would have run out. Defaults
    /// to 25 s.
    #[default(default_return_relayer_probe_backoff_max())]
    #[validate(custom(function = "validate_return_relayer_probe_or_cooldown"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_probe_backoff_max", with = "humantime_serde")
    )]
    pub probe_backoff_max: Duration,

    /// How long a relayer stays set aside without answering before it is reinstated anyway.
    ///
    /// A set-aside ends only when the peer is a witness again (its answers out of every silence for `2 *
    /// silence_after`, see `hold`), or here: it bounds the state and the pinging for a peer that is gone for good.
    /// If it is still dead and still gets traffic, the judge sets it aside again after a fresh silence. Every
    /// expiry without an answer doubles the lifetime of that peer's next set-aside, up to eight times this value,
    /// and an answer resets it (expiring un-silences, so SURBs that arrived meanwhile are spent into a peer that
    /// may still be dead until it is judged again). Not shorter than `probe_backoff_max`, at most 24 h. Defaults
    /// to 10 min.
    #[default(default_return_relayer_set_aside_max())]
    #[validate(custom(function = "validate_return_relayer_set_aside_max"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_set_aside_max", with = "humantime_serde")
    )]
    pub set_aside_max: Duration,

    /// How long after a relayer was reinstated because it answered, a new silence verdict on it is not acted on.
    ///
    /// With the hold off (`hold` zero), a peer that proved alive and is judged silent again within the cooldown is
    /// left alone until the cooldown has passed, and set aside then if it is still judged silent. It keeps a
    /// flapping relayer from being purged at every verdict. With a hold the verdict purges nothing, so the cooldown
    /// defers nothing: the relayer is set aside (held) at once, inside the cooldown as outside it, and a relayer
    /// silent for the whole hold is given up inside the cooldown as outside it. Between 100 ms and 10 min. Defaults
    /// to 30 s.
    #[default(default_return_relayer_cooldown())]
    #[validate(custom(function = "validate_return_relayer_probe_or_cooldown"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_cooldown", with = "humantime_serde")
    )]
    pub cooldown: Duration,

    /// Whether this node, as an Entry, keeps a Session's SURB generation when its counterparty says it has the dead
    /// relayer covered.
    ///
    /// The counterparty (the Exit) keeps a silent first return relayer's SURBs aside for a hold instead of using them,
    /// and names the relayer in set-aside notices (`KeepAliveFlag::SettingRelayersAside`, every other slot of the
    /// Session's keep-alive stream, every 2 s at the degraded period of 1 s) to the Sessions whose ring it marked for
    /// the relayer. It takes the relayer back inside the hold only once the relayer has answered again and its silence
    /// ended at least twice the silence threshold ago (4 s by default), not at its first answer, and then the naming
    /// stops; if the hold runs out first, it purges the SURBs and names the relayer to the end of the 45 s window,
    /// also when the relayer answers later (and also with a hold of zero).
    ///
    /// A verdict on a relayer the counterparty names skips the SURB generation advance only when the relayer is first
    /// on every stock SURB of the Session through it: the counterparty is not spending the SURBs it set aside, and
    /// advancing the generation would drop the healthy rest of its stock as well. A Session that also holds the
    /// relayer deeper on a return path (two hops and more) advances its generation as before, whatever hop the
    /// verdict is about: the counterparty sets aside only the SURBs with the relayer first, and the stock with it
    /// deeper would stay in use until it is used up (a verdict about the first hop does not show that the deeper
    /// hop is healthy). The cover is a lease: a cover is final once the relayer was still named the hold's cap
    /// (`MAX_RETURN_RELAYER_HOLD`) plus one notice spacing (2 s) after it began, whatever the notices do afterwards,
    /// because a lost notice can break a streak and never undoes it. If the notices stop earlier (the counterparty
    /// took the relayer back), replies that come home through the relayer settle the cover at once, and replies on
    /// the Session's other SURBs with none through the relayer withdraw it, but only once the notices have been
    /// absent for 9 s (`hopr_surb_cover_withdrawn_total`): the generation is then advanced after all. The Entry
    /// believes a notice for 5 s after it arrived, so a degraded period above 2 s, or more than four relayers set
    /// aside at once, leaves gaps in what is named, and the verdicts then are not covered.
    ///
    /// What keeping the generation costs is time to the stop. The replies the counterparty spends into the dead
    /// relayer end at its own silence verdict, 2.1 to 2.4 s after the relayer died when it is under steady traffic
    /// (`silence_after` and the judge's tick), where the generation advance ended them at this node's verdict and its
    /// confirmation, 1.4 to 2.4 s after the death. Measured in the PIX relay-loss scenarios over one-hop return paths
    /// (130 replies a second, half of them through the relayer): with this node's verdict 0.9 s after the death a
    /// Session loses about 155 replies where the advance lost about 130, and with the verdict at 1.9 s about 220 where
    /// the advance lost about 250. The PIX cycle the death falls into recovers 5 to 8 s later, with as many shares
    /// minted by then as with the advance: an advance drops the stock and refills it several times faster than replies
    /// spend it, which carries the cycle through that many shares at once. A Session that advances its generation as
    /// before (it holds the relayer deeper somewhere) loses what it lost before.
    ///
    /// When false, every verdict advances the generation as before, and `notice_wait` is not waited either. It acts on
    /// this node's own verdicts, so it does not need `set_aside` or `enabled` here, and the counterparty sends its
    /// notices whatever this says. Defaults to true.
    #[default(default_return_relayer_keep_generation_when_covered())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_keep_generation_when_covered")
    )]
    pub keep_generation_when_covered: bool,

    /// How long this node, as an Entry, waits for a set-aside notice before it gives up a Session's stock for a dead
    /// relayer.
    ///
    /// Under load the Entry's own verdict on a dead return relayer can come before the Exit has set it aside (1 to 7 s
    /// after the fault, against 2.3 to 3.2 s for the Exit), and a verdict acted on at once would advance the SURB
    /// generation and drop the stock the notice would have covered. For a counterparty that has shown it sends notices
    /// (the capability mark on its level reports), a verdict a notice can cover (the relayer is first on every stock
    /// SURB of the Session through it) is therefore left alone for this long, counted from the flush that first found
    /// it ready. A notice that names the relayer meanwhile makes it a covered write-off; after the wait it is a
    /// generation advance as before. The relayer is out of every path from the verdict on, so nothing new is minted
    /// through it meanwhile, and the Session mints no SURBs at all while a pair of it waits (a bump at the end of the
    /// wait wipes what was minted by then; nothing is lost that was not minted). What the wait costs is the replies
    /// the counterparty spends into the relayer meanwhile, from the stock it holds. A Session without rate control
    /// has nothing to pause. A relayer revived inside the wait and dead again within the cooldown (two minutes)
    /// bumps without a new wait: the wait started at the first flush that found the pair ready (a pair that was
    /// covered before waits anew at each death). `0` switches the wait off. At most 10 s. Defaults to 3 s.
    #[default(default_return_relayer_notice_wait())]
    #[validate(custom(function = "validate_return_relayer_notice_wait"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_notice_wait", with = "humantime_serde")
    )]
    pub notice_wait: Duration,

    /// How long this node, as an Exit, keeps the SURBs of a relayer it has judged silent aside before it gives them
    /// up.
    ///
    /// At the verdict the Exit stops *using* the relayer's SURBs (in the rings that another first relayer of the same
    /// stock vouches for) but keeps them, unbooked, where the Session's level report still counts them. A relayer that
    /// was only slow gets them back, at the places their arrival gives them, once the judge counts it as a witness
    /// again: fresh, and out of its silence for `2 * silence_after` (a first answer after a silence says only that it
    /// delivered something sent that long ago; the rule waits out the answers that were in flight during the silence,
    /// it does not measure how old an answer is, so a link that delays every datagram by a steady time, which gives
    /// answers without a gap, is taken back while its answers are still late). A purged share-bearing SURB is a PIX
    /// share lost for good, a held one costs nothing. While it is held the relayer is probed every second.
    ///
    /// When the hold runs out, counted from the moment the relayer was first set aside, whatever the relayer is doing,
    /// the SURBs are purged and booked. A relayer that is taken back later than that is reinstated by the same rule
    /// after the give-up, and its ring keeps naming it to the end of its notice window; with the default 10 s, a
    /// silence of up to about 6 to 8 s costs nothing. A ring that stayed held because no other first relayer of
    /// its stock answered at the give-up is given up when one does. The expiry of a set-aside (`set_aside_max`,
    /// longer than the hold) returns what is still held to service, as it returns the relayer.
    ///
    /// `0` switches the hold off: the verdict purges at once. The rest is as with a hold: a purged relayer stays named
    /// in the notices to the end of their window also when it is reinstated, and a relayer is taken back by the
    /// witness rule (after it answered again for twice `silence_after`), not at its first answer. At most 15 s, and
    /// shorter than `set_aside_max`. Defaults to 10 s.
    #[default(default_return_relayer_hold())]
    #[validate(custom(function = "validate_return_relayer_hold"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_return_relayer_hold", with = "humantime_serde")
    )]
    pub hold: Duration,
}

fn default_return_relayer_keep_generation_when_covered() -> bool {
    true
}

/// Complete configuration of the HOPR protocol stack.
#[derive(Debug, smart_default::SmartDefault, Validate, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[validate(schema(function = "validate_pix_supervision_pairing", skip_on_field_errors = false))]
pub struct HoprProtocolConfig {
    /// Libp2p-related transport configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub transport: TransportConfig,
    /// HOPR packet pipeline configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub packet: HoprPacketPipelineConfig,
    /// Probing protocol configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub probe: ProbeConfig,
    /// Priority scheduling of the outgoing traffic classes.
    ///
    /// The class order is fixed: session data (pongs included), then probes, then noise. The probe
    /// share is the only configurable part.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub output_priority: crate::output_priority::OutputPriorityConfig,
    /// Session protocol global configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub session: SessionGlobalConfig,
    /// Global configuration for the PIX.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub pix: PixGlobalConfig,
    /// Per-node PIX session configuration for incoming sessions.
    #[validate(custom(function = "validate_incoming_session_pix_config"))]
    #[cfg_attr(feature = "serde", serde(default))]
    pub incoming_session_pix_config: IncomingSessionPixConfig,
    /// Mixer configuration.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub mixer: MixerConfig,
    /// Simulated transit latency shim between the mixer output and the wire.
    ///
    /// When `Some`, a Gaussian-jittered FIFO delay is inserted before every forwarded
    /// packet — simulating WAN-link transit time in a local cluster test run.
    /// Set `None` (the default) in production: zero overhead.
    #[cfg_attr(feature = "serde", serde(default))]
    pub transit_latency: Option<TransitLatencyConfig>,
    /// Per-peer egress stream configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub stream: StreamProtocolConfig,
    /// Path planner configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub path_planner: crate::path::PathPlannerConfig,
    /// Detector for next hops that stop acknowledging, and the set-aside of silent first return relayers that acts on
    /// its verdicts.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub return_relayer_silence: ReturnRelayerSilenceConfig,
    /// Interval at which per-peer protocol conformance counters are flushed
    /// into the network graph.
    ///
    /// Default is 15 seconds.
    #[default(default_counter_flush_interval())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_counter_flush_interval", with = "humantime_serde")
    )]
    pub counter_flush_interval: Duration,
    /// Interval at which SURB round-trip counts are flushed into the network graph.
    ///
    /// Default is 1 second.
    #[default(default_surb_flush_interval())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_surb_flush_interval", with = "humantime_serde")
    )]
    pub surb_flush_interval: Duration,
    /// How long a relayer's SURB reply races are remembered when judging its health, in multiples of
    /// its own typical margin plus spread. Longer is steadier but slower to notice a stall and to
    /// forgive a recovery. `0` judges dead or healthy only.
    #[default(default_latency_race_memory())]
    #[cfg_attr(feature = "serde", serde(default = "default_latency_race_memory"))]
    pub latency_race_memory: u32,
    /// How hard relayer health bites in path selection: the graph gets `health^weight`. `1` as judged,
    /// above `1` harsher, `0` switches the mitigation off, dead relayers included: nothing is written off
    /// and no SURB generation is advanced either. Must be finite.
    #[default(default_relayer_health_weight())]
    #[validate(custom(function = "validate_relayer_health_weight"))]
    #[cfg_attr(feature = "serde", serde(default = "default_relayer_health_weight"))]
    pub relayer_health_weight: f64,
}

fn default_latency_race_memory() -> u32 {
    4
}

fn default_relayer_health_weight() -> f64 {
    1.0
}

/// Rejects a negative or non-finite `relayer_health_weight`. A minimum alone lets NaN and `+inf` through:
/// `health^NaN` is NaN, and `health^inf` zeroes every health below one, either way dropping valid paths
/// from weighted selection.
fn validate_relayer_health_weight(value: f64) -> Result<(), ValidationError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(ValidationError::new(
            "relayer health weight must be finite and non-negative",
        ))
    }
}

/// Rejects a supervisor whose deadlines its own node's reconstructor cannot honour.
///
/// The deadlines the Exit-side supervisor derives from `incoming_session_pix_config` have to agree
/// with the reconstructor's lifetimes: a supervisor that waits longer than the reconstructor keeps
/// state is waiting on an SSA that can no longer be completed.
///
/// It lives on [`HoprProtocolConfig`] rather than beside the other `incoming_session_pix_config`
/// checks because the two halves are *siblings*, and a field validator sees only its own field. The
/// reconstructor became operator-settable under `pix.reconstructor`, and validating the supervisor
/// against `SsaReconstructorConfig::default()` from inside the sibling would then certify a pairing
/// the node does not run — passing for every operator who changed `unused_verifier_lifetime` or
/// `max_ack_await_time`, which are precisely the values this check is about. Reaching both is the
/// whole point, so the check has to sit where both are in scope.
///
/// [`ssa_reconstructor`](crate::ssa_reconstructor) builds from the same field, so what is validated
/// here is what the node installs.
fn validate_pix_supervision_pairing(cfg: &HoprProtocolConfig) -> Result<(), ValidationError> {
    hopr_transport_session::validate_pix_supervision(
        &cfg.incoming_session_pix_config.supervisor_config(),
        &cfg.pix.reconstructor.into(),
    )
    .map_err(|error| {
        let mut e = ValidationError::new("pix supervision deadlines conflict with the reconstructor's lifetimes");
        e.message = Some(error.to_string().into());
        e
    })
}

/// Rejects an [`IncomingSessionPixConfig`] that cannot work.
///
/// Three independent failures, all of which would otherwise only show up at runtime:
///
/// `quota_range` is operator-settable, and an empty (inverted) range silently makes
/// `check_pix_params` reject every offered PIX parameter set, which surfaces only as
/// `UnacceptablePixParams` errors at Session establishment time.
///
/// `max_recovery_time` has to leave a whole cycle at the widest dimensions this Exit will *accept*
/// time to complete, or it closes honest Sessions partway through one. With fill enabled that is
/// judged at `fill.max_rate`, counted up to [`MAX_ASSUMED_SESSION_PACKET_RATE`]; without it, at that
/// rate itself, so only a deadline no Session could meet is refused. The check is possible at all only because the
/// quota counts the surplus: `quota_range.end()` prices every share a cycle emits, so the packet count follows by
/// division with nothing left to guess.
///
/// And `max_live_cycle_bytes` has to admit at least one Session at those same widest dimensions,
/// or the Exit advertises a `quota_range` whose top it will always refuse for want of budget —
/// again as a Start error the operator cannot attribute. Deliberately *one* Session and not
/// `maximum_managed_sessions` of them: this budget exists precisely because that product is a
/// number no node holds, so checking it here would only ever reject the shipping defaults.
fn validate_incoming_session_pix_config(cfg: &IncomingSessionPixConfig) -> Result<(), ValidationError> {
    hopr_transport_session::validate_incoming_session_pix_config(cfg, MAX_ASSUMED_SESSION_PACKET_RATE).map_err(
        |error| {
            let mut e = ValidationError::new("invalid incoming PIX configuration");
            e.message = Some(error.to_string().into());
            e
        },
    )
}

/// Global configuration for the Protocol for Incentivization of eXits (PIX).
#[derive(Clone, Copy, Debug, PartialEq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct PixGlobalConfig {
    /// Number of parts an SSA is split into.
    ///
    /// This scales will with the CPU parallelism.
    ///
    /// Defaults to [`DEFAULT_PIX_POLYS_PER_SSA`], which is also what
    /// [`IncomingSessionPixConfig::quota_range`] is derived from — changing this without
    /// widening the peer Exit's `quota_range` accordingly will get the Session rejected.
    ///
    /// The range below bounds this field alone, and nothing bounds its product with
    /// [`ssa_part_size`](Self::ssa_part_size) beyond the two ranges. The product is this node's own
    /// generation cost and the quota it pays for, and the peer Exit bounds the quota it will serve with
    /// its `quota_range` when the Session is initiated — before this node has generated anything,
    /// since polynomials are built only once the Exit asks for a cycle with an `SsaRequest`. An
    /// oversized offer therefore costs one refused initiation. A local ceiling on the product used to
    /// sit here on the premise that the refusal arrived after generation, which it does not.
    #[validate(range(min = 8, max = 16192))]
    #[default(DEFAULT_PIX_POLYS_PER_SSA as usize)]
    pub num_ssa_parts: usize,

    /// Number of shares required to reconstruct an SSA part.
    ///
    /// This does not scale well with CPU parallelism.
    ///
    /// Defaults to [`DEFAULT_PIX_SHARES_PER_POLY`]. See [`num_ssa_parts`](Self::num_ssa_parts)
    /// for the interaction with the Exit's accepted quota range, and for why the two are not bounded
    /// together. Capped at 255 because the threshold is one byte of the negotiated
    /// [`PixParams`](hopr_protocol_pix::PixParams) word — see
    /// [`MAX_POLY_THRESHOLD`](hopr_protocol_pix::MAX_POLY_THRESHOLD).
    #[validate(range(min = 2, max = 255))]
    #[default(DEFAULT_PIX_SHARES_PER_POLY as usize)]
    pub ssa_part_size: usize,

    /// Number of shares sent in addition to `ssa_part_size` to reconstruct an SSA part.
    ///
    /// This is used to account for potential packet loss but makes it take longer for the
    /// other side to reconstruct the entire SSA from all its parts. This is because if
    /// no packet loss is present, the other side can reconstruct the SSA from fewer shares.
    ///
    /// **Leave unset unless you have measured your return-path loss.** `None` derives the surplus
    /// from [`num_ssa_parts`](Self::num_ssa_parts) and [`ssa_part_size`](Self::ssa_part_size) via
    /// [`default_surplus_for`](hopr_protocol_pix::default_surplus_for), which sizes it so that a
    /// cycle still recovers at 99 % when half of all shares go missing — 79 at the deployed
    /// `4096 × 32`. Read [`surplus_shares`](Self::surplus_shares) for the resolved value.
    ///
    /// It depends on both dimensions because a cycle recovers only if *every* polynomial does: one
    /// polynomial survives with probability `P(Binom(ssa_part_size + surplus, 1 − loss) >=
    /// ssa_part_size)`, and the cycle with that raised to the power `num_ssa_parts`. Setting an
    /// absolute count therefore means a different loss tolerance at every split.
    ///
    /// The factor is what matters, because it is what this costs. A polynomial leaves the
    /// generator's queue at `ssa_part_size + surplus` shares whether or not any were
    /// lost, so this is service the Exit performs in every case — and since the surplus travels to
    /// the peer as part of the negotiated [`PixParams`](hopr_protocol_pix::PixParams), the per-SSA
    /// quota counts it and the deposit pays for it. It buys loss tolerance, and it is charged for
    /// like any other insurance: on purchase, not on claim.
    ///
    /// Raising it therefore costs money rather than earning free service, which is the way round it
    /// should be. It used to be the other way: the surplus was excluded from the quota, so the
    /// rational Entry raised this dial to take traffic it was not billed for.
    ///
    /// Capped at 255 because it is the other byte of that word, and at nothing tighter: how much
    /// insurance a path needs is a property of its loss rate, and the surplus that a 50 % loss needs
    /// exceeds the threshold at every split in the deployed range.
    #[validate(range(min = 0, max = 255))]
    pub additional_shares: Option<usize>,

    /// Maximum number of SSA commitments this node, acting as an Entry, accepts in a single
    /// `SsaRequest` from an Exit.
    ///
    /// This is a protection against a misbehaving Exit rather than a preference: each accepted entry
    /// costs a full client commitment, its own burst of `SsaCommit` packets and its own on-chain
    /// deposit, so an uncapped request would let one inbound packet amplify into minutes of CPU and
    /// as many simultaneous deposits as the wire format admits (27). An over-cap request is rejected
    /// in full before any of that work starts.
    ///
    /// **Must be at least the `ssas_per_request` of every Exit this node uses.** The batch size is not
    /// negotiated — the Exit cannot learn this value — so an Exit batching above it has every request
    /// rejected, and every such Session is lost. The refusal is reported to the Exit as an
    /// `UnacceptablePixParams` `SessionError` so it fails in about a round trip rather than as a
    /// deposit timeout minutes later, but raising the Exit side still requires raising this in step.
    ///
    /// Defaults to 2, minimum 1, maximum 9 (`MAX_SSA_BATCH_SIZE`).
    #[validate(range(min = 1, max = 9))]
    #[default(DEFAULT_MAX_SSAS_PER_SSA_REQUEST)]
    pub max_ssas_per_request: usize,

    /// Exit-side SSA reconstructor configuration.
    ///
    /// Nested rather than flattened so the whole PIX surface stays under one key, and so that
    /// Exit-side capacity does not intermix with the Entry-side dimensions above.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub reconstructor: PixReconstructorConfig,
}

impl PixGlobalConfig {
    /// Surplus shares per polynomial: the operator's value if set, otherwise derived from
    /// [`num_ssa_parts`](Self::num_ssa_parts) and [`ssa_part_size`](Self::ssa_part_size).
    ///
    /// Every reader must go through this rather than the field. The field is `Option` precisely
    /// because serde cannot express "default to a function of a sibling", so the field alone is not
    /// the configuration — reading it directly is how the unset case would silently become zero
    /// surplus, i.e. no loss tolerance at all.
    pub fn surplus_shares(&self) -> usize {
        self.additional_shares.unwrap_or_else(|| {
            hopr_protocol_pix::default_surplus_for(
                self.num_ssa_parts.min(u16::MAX as usize) as u16,
                self.ssa_part_size.min(u8::MAX as usize) as u8,
            ) as usize
        })
    }
}

/// Rejects a reconstructor configuration that [`SsaReconstructorConfig`] itself would reject.
///
/// The mirror below deliberately carries no `range` attributes of its own. Every bound on those
/// seven fields is a property of the reconstructor, not of this crate, so the protocol type stays
/// the single source of truth for them and this delegates rather than restating. A restated range
/// is simply a second place to forget when the first one moves.
///
/// `validator` schema functions return one [`ValidationError`], so the inner [`ValidationErrors`]
/// is folded into its message — [`validate_incoming_session_pix_config`] above is the existing
/// precedent in this file for a hand-written check that reaches into another crate.
fn validate_pix_reconstructor_config(cfg: &PixReconstructorConfig) -> Result<(), ValidationError> {
    SsaReconstructorConfig::from(*cfg).validate().map_err(|errors| {
        let mut error = ValidationError::new("pix reconstructor configuration is out of range");
        error.message = Some(errors.to_string().into());
        error
    })
}

/// Operator-facing mirror of [`SsaReconstructorConfig`], the Exit-side share reconstructor.
///
/// Stands in the same relationship to the protocol type that the fields of [`PixGlobalConfig`]
/// stand in to `SsaGeneratorConfig`: `hopr-protocol-pix` owns the type the reconstructor is built
/// from, and this crate owns the shape an operator writes. It exists because none of these seven
/// values was reachable from a config file at all — both production constructors took
/// `SsaReconstructorConfig::default()`, so the Exit side of PIX was unconfigurable while the Entry
/// side was not.
///
/// Duplicating seven fields is the price of the mirror, and two guards pay it. The [`From`] impl
/// below is written exhaustively, so a field added to [`SsaReconstructorConfig`] fails to compile
/// until it is mirrored here; and `pix_reconstructor_mirror_matches_the_protocol_defaults` asserts
/// the two default sets still agree. Validation is not duplicated at all — see
// `validate_pix_reconstructor_config` is deliberately unlinked: it is module-private, so an
// intra-doc link from this public type trips `rustdoc::private_intra_doc_links`, which the
// `nix build .#docs` job builds as an error.
/// `validate_pix_reconstructor_config`.
///
/// Each field's rationale lives on the protocol type and is linked rather than copied, since a
/// third copy of the same prose is a third thing to keep true.
#[derive(Clone, Copy, Debug, PartialEq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
#[validate(schema(function = "validate_pix_reconstructor_config", skip_on_field_errors = false))]
pub struct PixReconstructorConfig {
    /// Time until the complete commitment to an SSA must be received.
    ///
    /// Defaults to 2 minutes. See
    /// [`SsaReconstructorConfig::incomplete_commitment_lifetime`].
    #[default(SsaReconstructorConfig::DEFAULT_INCOMPLETE_COMMITMENT_LIFETIME)]
    #[cfg_attr(feature = "serde", serde(with = "humantime_serde"))]
    pub incomplete_commitment_lifetime: Duration,

    /// Maximum time an SSA cycle can go without progress before it is discarded.
    ///
    /// Defaults to 30 minutes. See [`SsaReconstructorConfig::unused_verifier_lifetime`].
    #[default(SsaReconstructorConfig::DEFAULT_UNUSED_VERIFIER_LIFETIME)]
    #[cfg_attr(feature = "serde", serde(with = "humantime_serde"))]
    pub unused_verifier_lifetime: Duration,

    /// Maximum number of peers tracked simultaneously with unacknowledged shares.
    ///
    /// Defaults to 2000, minimum 10. See [`SsaReconstructorConfig::max_tracked_peers`].
    #[default(SsaReconstructorConfig::DEFAULT_MAX_TRACKED_PEERS)]
    pub max_tracked_peers: usize,

    /// Maximum number of awaited acknowledgements held **per peer**.
    ///
    /// Defaults to 1 000 000, minimum 10 000. See [`SsaReconstructorConfig::max_awaiting_acks`].
    #[default(SsaReconstructorConfig::DEFAULT_MAX_AWAITING_ACKS)]
    pub max_awaiting_acks: usize,

    /// Maximum time an acknowledgement is awaited before its share is discarded.
    ///
    /// Defaults to 30 seconds. See [`SsaReconstructorConfig::max_ack_await_time`].
    #[default(SsaReconstructorConfig::DEFAULT_MAX_ACK_AWAIT_TIME)]
    #[cfg_attr(feature = "serde", serde(with = "humantime_serde"))]
    pub max_ack_await_time: Duration,

    /// Whether to use the batch verification algorithm for acknowledgements.
    ///
    /// Defaults to `false`. See [`SsaReconstructorConfig::use_batch_verification`], which records
    /// the measurements behind that default and why the knob was kept rather than removed.
    #[default(SsaReconstructorConfig::DEFAULT_USE_BATCH_VERIFICATION)]
    pub use_batch_verification: bool,

    /// Fraction of reconstructed polynomials at which an early recovery notification is emitted.
    ///
    /// Defaults to 0.85, range 0.0..=1.0. See
    /// [`SsaReconstructorConfig::early_recovery_threshold`].
    #[default(SsaReconstructorConfig::DEFAULT_EARLY_RECOVERY_THRESHOLD)]
    pub early_recovery_threshold: f64,

    /// Ceiling on the total awaiting-acknowledgement state held across every peer, in bytes.
    ///
    /// Defaults to 1 GiB, minimum 25 600 B — 64 entries at the measured per-entry cost. That floor
    /// is a sanity check rather than a sizing recommendation; see
    /// [`SsaReconstructorConfig::max_ack_buffer_bytes`], which is where it is enforced and why it is
    /// deliberately low.
    ///
    /// This — not the product of [`max_tracked_peers`](Self::max_tracked_peers) and
    /// [`max_awaiting_acks`](Self::max_awaiting_acks) — is what bounds the reconstructor's
    /// acknowledgement buffer, and the reconstructor enforces it as shares arrive rather than
    /// checking a workload model here. A model would have to assume a Session count and a packet
    /// rate; `maximum_managed_sessions` validates to 100 000 and `SessionCapability::NoRateControl`
    /// removes the rate limiter, so neither assumption survives contact with a legal configuration.
    #[default(SsaReconstructorConfig::DEFAULT_MAX_ACK_BUFFER_BYTES)]
    pub max_ack_buffer_bytes: usize,
}

impl From<PixReconstructorConfig> for SsaReconstructorConfig {
    /// Both sides are written out exhaustively, with no `..Default::default()` on either.
    ///
    /// That is the guard the mirror rests on: a field added to [`SsaReconstructorConfig`] leaves
    /// this initialiser incomplete and a field added to [`PixReconstructorConfig`] leaves the
    /// pattern incomplete, so either one fails to compile until it is mirrored. Struct update
    /// syntax would compile in both directions and silently pin the new knob to its default.
    fn from(cfg: PixReconstructorConfig) -> Self {
        let PixReconstructorConfig {
            incomplete_commitment_lifetime,
            unused_verifier_lifetime,
            max_tracked_peers,
            max_awaiting_acks,
            max_ack_await_time,
            use_batch_verification,
            early_recovery_threshold,
            max_ack_buffer_bytes,
        } = cfg;

        Self {
            incomplete_commitment_lifetime,
            unused_verifier_lifetime,
            max_tracked_peers,
            max_awaiting_acks,
            max_ack_await_time,
            use_batch_verification,
            early_recovery_threshold,
            max_ack_buffer_bytes,
        }
    }
}

/// Configuration of the HOPR packet pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct HoprPacketPipelineConfig {
    /// HOPR packet codec configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub codec: HoprCodecConfig,
    /// Configuration of unacknowledged tickets processing.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub ack_processor: HoprUnacknowledgedTicketProcessorConfig,
    /// Single Use Reply Block (SURB) handling configuration
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub surb_store: SurbStoreConfig,
    /// Packet pipeline configuration controlling output/input concurrency and acknowledgement processing
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub pipeline: PacketPipelineConfig,
}

regex!(is_dns_address_regex "^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\\.)*[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$");

/// Check whether the string looks like a valid domain.
#[inline]
pub fn looks_like_domain(s: &str) -> bool {
    is_dns_address_regex(s)
}

/// Check whether the string is an actual reachable domain.
pub fn is_reachable_domain(host: &str) -> bool {
    host.to_socket_addrs().is_ok_and(|i| i.into_iter().next().is_some())
}

/// Enumeration of possible host types.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HostType {
    /// IPv4 based host
    IPv4(String),
    /// DNS based host
    Domain(String),
}

impl validator::Validate for HostType {
    fn validate(&self) -> Result<(), ValidationErrors> {
        match &self {
            HostType::IPv4(ip4) => validate_ipv4_address(ip4).map_err(|e| {
                let mut errs = ValidationErrors::new();
                errs.add("ipv4", e);
                errs
            }),
            HostType::Domain(domain) => validate_dns_address(domain).map_err(|e| {
                let mut errs = ValidationErrors::new();
                errs.add("domain", e);
                errs
            }),
        }
    }
}

impl Default for HostType {
    fn default() -> Self {
        HostType::IPv4("127.0.0.1".to_owned())
    }
}

/// Configuration of the listening host.
///
/// This is used for the P2P and REST API listeners.
///
/// Intentionally has no default because it depends on the use case.
#[derive(Debug, Validate, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct HostConfig {
    /// Host on which to listen
    #[cfg_attr(feature = "serde", serde(default))]
    pub address: HostType,
    /// Listening TCP or UDP port (mandatory).
    #[validate(range(min = 1u16))]
    #[cfg_attr(feature = "serde", serde(default))]
    pub port: u16,
}

impl FromStr for HostConfig {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ip_or_dns, str_port) = match s.split_once(':') {
            None => return Err("Invalid host, is not in the '<host>:<port>' format".into()),
            Some(split) => split,
        };

        let port = str_port.parse().map_err(|e: ParseIntError| e.to_string())?;

        if validator::ValidateIp::validate_ipv4(&ip_or_dns) {
            Ok(Self {
                address: HostType::IPv4(ip_or_dns.to_owned()),
                port,
            })
        } else if looks_like_domain(ip_or_dns) {
            Ok(Self {
                address: HostType::Domain(ip_or_dns.to_owned()),
                port,
            })
        } else {
            Err("Not a valid IPv4 or domain host".into())
        }
    }
}

impl Display for HostConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}:{}", self.address, self.port)
    }
}

fn default_multiaddr_transport(port: u16) -> String {
    cfg_if::cfg_if! {
        if #[cfg(feature = "p2p-announce-quic")] {
            // In case we run on a Dappnode-like device, presumably behind NAT, we fall back to TCP
            // to circumvent issues with QUIC in such environments. To make this work reliably,
            // we would need proper NAT traversal support.
            let on_dappnode = std::env::var("DAPPNODE")
                .map(|v| v.to_lowercase() == "true")
                .unwrap_or(false);

            // Using HOPRD_NAT a user can overwrite the default behaviour even on a Dappnode-like device
            let uses_nat = std::env::var("HOPRD_NAT")
                .map(|v| v.to_lowercase() == "true")
                .unwrap_or(on_dappnode);

            if uses_nat {
                format!("tcp/{port}")
            } else {
                format!("udp/{port}/quic-v1")
            }
        } else {
            format!("tcp/{port}")
        }
    }
}

impl TryFrom<&HostConfig> for Multiaddr {
    type Error = HoprTransportError;

    fn try_from(value: &HostConfig) -> Result<Self, Self::Error> {
        match &value.address {
            HostType::IPv4(ip) => Multiaddr::from_str(
                format!("/ip4/{}/{}", ip.as_str(), default_multiaddr_transport(value.port)).as_str(),
            )
            .map_err(|e| HoprTransportError::Api(e.to_string())),
            HostType::Domain(domain) => Multiaddr::from_str(
                format!("/dns4/{}/{}", domain.as_str(), default_multiaddr_transport(value.port)).as_str(),
            )
            .map_err(|e| HoprTransportError::Api(e.to_string())),
        }
    }
}

fn validate_ipv4_address(s: &str) -> Result<(), ValidationError> {
    if validator::ValidateIp::validate_ipv4(&s) {
        let ipv4 = std::net::Ipv4Addr::from_str(s)
            .map_err(|_| ValidationError::new("Failed to deserialize the string into an ipv4 address"))?;

        if ipv4.is_private() || ipv4.is_multicast() || ipv4.is_unspecified() {
            return Err(ValidationError::new(
                "IPv4 cannot be private, multicast or unspecified (0.0.0.0)",
            ))?;
        }
        Ok(())
    } else {
        Err(ValidationError::new("Invalid IPv4 address provided"))
    }
}

fn validate_dns_address(s: &str) -> Result<(), ValidationError> {
    if looks_like_domain(s) || is_reachable_domain(s) {
        Ok(())
    } else {
        Err(ValidationError::new("Invalid DNS address provided"))
    }
}

/// Configuration of the physical transport mechanism.
#[derive(Debug, Default, Validate, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TransportConfig {
    /// When true, assume that the node is running in an isolated network and does
    /// not need any connection to nodes outside the subnet
    #[cfg_attr(feature = "serde", serde(default))]
    pub announce_local_addresses: bool,
    /// When true, assume a testnet with multiple nodes running on the same machine
    /// or in the same private IPv4 network
    #[cfg_attr(feature = "serde", serde(default))]
    pub prefer_local_addresses: bool,
}

const DEFAULT_SESSION_IDLE_TIMEOUT: Duration = Duration::from_mins(3);

const SESSION_IDLE_MIN_TIMEOUT: Duration = Duration::from_secs(2);

const DEFAULT_SESSION_ESTABLISH_RETRY_DELAY: Duration = Duration::from_secs(2);

const DEFAULT_SESSION_ESTABLISH_MAX_RETRIES: usize = 3;

const DEFAULT_SESSION_BALANCER_SAMPLING: Duration = Duration::from_millis(100);

const DEFAULT_SESSION_BALANCER_BUFFER_DURATION: Duration = Duration::from_secs(5);

const DEFAULT_MAXIMUM_MANAGED_SESSIONS: usize = 100;

fn default_session_balancer_buffer_duration() -> Duration {
    DEFAULT_SESSION_BALANCER_BUFFER_DURATION
}

fn default_session_establish_max_retries() -> usize {
    DEFAULT_SESSION_ESTABLISH_MAX_RETRIES
}

fn default_session_idle_timeout() -> Duration {
    DEFAULT_SESSION_IDLE_TIMEOUT
}

fn default_session_establish_retry_delay() -> Duration {
    DEFAULT_SESSION_ESTABLISH_RETRY_DELAY
}

fn default_session_balancer_sampling() -> Duration {
    DEFAULT_SESSION_BALANCER_SAMPLING
}

fn default_max_managed_sessions() -> usize {
    DEFAULT_MAXIMUM_MANAGED_SESSIONS
}

/// Transport-layer default for the SURB balance notification period; this is the effective default
/// for [`SessionGlobalConfig::surb_balance_notify_period`] (15s). It deliberately overrides the
/// lower-level fallback in `SessionManagerConfig` (whose own field default is `None`) with a 15s
/// cadence, so the Entry's dead-reckoned estimate of the Exit's SURB buffer is corrected often
/// enough to keep the SURB balancer from under-producing (and starving the Exit) under drift,
/// without the per-session keep-alive overhead of the previous 2s cadence. The 1s floor is enforced
/// downstream by `SessionManager::new` (`MIN_SURB_BUFFER_NOTIFICATION_PERIOD`).
fn default_session_surb_balance_notify_period() -> Option<Duration> {
    Some(Duration::from_secs(15))
}

/// Transport-layer default for the Exit's degraded notification period: 1s.
///
/// Fast enough to corroborate a dead-relayer verdict inside the 15s test gate from a 15s base
/// cadence, and no faster than the floor `SessionManager::new` enforces anyway.
fn default_session_surb_degraded_notify_period() -> Option<Duration> {
    Some(Duration::from_secs(1))
}

/// Transport-layer default for [`SessionGlobalConfig::surb_idle_notify_period`]: 45s.
fn default_session_surb_idle_notify_period() -> Option<Duration> {
    Some(Duration::from_secs(45))
}

/// Transport-layer default for the Exit's refusal reply budget: a burst of 32, then one reply a second.
fn default_session_refusal_reply_budget() -> Option<RefusalReplyBudget> {
    Some(RefusalReplyBudget::default())
}

fn default_session_max_frames_behind_gap() -> Option<usize> {
    Some(256)
}

fn default_session_forward_receipts() -> bool {
    true
}

fn default_session_surb_target_notify() -> bool {
    true
}

fn validate_session_idle_timeout(value: &Duration) -> Result<(), ValidationError> {
    if SESSION_IDLE_MIN_TIMEOUT <= *value {
        Ok(())
    } else {
        Err(ValidationError::new("session idle timeout is too low"))
    }
}

fn validate_balancer_sampling(value: &Duration) -> Result<(), ValidationError> {
    if MIN_BALANCER_SAMPLING_INTERVAL <= *value {
        Ok(())
    } else {
        Err(ValidationError::new("balancer sampling interval is too low"))
    }
}

fn validate_balancer_buffer_duration(value: &Duration) -> Result<(), ValidationError> {
    if MIN_SURB_BUFFER_DURATION <= *value {
        Ok(())
    } else {
        Err(ValidationError::new("minmum SURB buffer duration is too low"))
    }
}

fn validate_surb_balance_notify_period(value: &Duration) -> Result<(), ValidationError> {
    // `custom` on an `Option` field skips `None` and passes the inner value on `Some`.
    if *value >= Duration::from_secs(1) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "SURB balance notify period must be at least 1 second",
        ))
    }
}

fn validate_surb_degraded_notify_period(value: &Duration) -> Result<(), ValidationError> {
    if *value >= Duration::from_secs(1) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "SURB degraded notify period must be at least 1 second",
        ))
    }
}

fn validate_surb_idle_notify_period(value: &Duration) -> Result<(), ValidationError> {
    if *value >= Duration::from_secs(1) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "SURB idle notify period must be at least 1 second",
        ))
    }
}

fn validate_refusal_reply_budget(value: &RefusalReplyBudget) -> Result<(), ValidationError> {
    if value.refill_period >= MIN_REFUSAL_REPLY_REFILL_PERIOD {
        Ok(())
    } else {
        Err(ValidationError::new(
            "refusal reply budget refill period must be at least 1 millisecond",
        ))
    }
}

/// Global configuration of Sessions and the Session manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Validate, smart_default::SmartDefault)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SessionGlobalConfig {
    /// Maximum time before an idle Session is closed.
    ///
    /// Defaults to 3 minutes.
    #[validate(custom(function = "validate_session_idle_timeout"))]
    #[default(default_session_idle_timeout())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_session_idle_timeout", with = "humantime_serde")
    )]
    pub idle_timeout: Duration,

    /// Maximum number of Sessions that can be managed by the Session manager.
    ///
    /// Default is 100, minimum is 2, maximum is 100 000.
    #[validate(range(min = 2, max = 100_000))]
    #[default(default_max_managed_sessions())]
    #[cfg_attr(feature = "serde", serde(default = "default_max_managed_sessions"))]
    pub maximum_managed_sessions: usize,

    /// Maximum retries to attempt to establish the Session
    /// Set 0 for no retries.
    ///
    /// Defaults to 3, maximum is 20.
    #[validate(range(min = 0, max = 20))]
    #[default(default_session_establish_max_retries())]
    #[cfg_attr(feature = "serde", serde(default = "default_session_establish_max_retries"))]
    pub establish_max_retries: usize,

    /// Delay between Session establishment retries.
    ///
    /// Default is 2 seconds.
    #[default(default_session_establish_retry_delay())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_session_establish_retry_delay", with = "humantime_serde")
    )]
    pub establish_retry_timeout: Duration,

    /// Sampling interval for SURB balancer in milliseconds.
    ///
    /// Default is 100 milliseconds.
    #[validate(custom(function = "validate_balancer_sampling"))]
    #[default(default_session_balancer_sampling())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_session_balancer_sampling", with = "humantime_serde")
    )]
    pub balancer_sampling_interval: Duration,

    /// Minimum runway of received SURBs in seconds.
    ///
    /// This applies to incoming Sessions on Exit nodes only and is the main indicator of how
    /// the egress traffic will be shaped, unless the `NoRateControl` Session
    /// capability is specified during initiation.
    ///
    /// Default is 5 seconds, minimum is 1 second.
    #[validate(custom(function = "validate_balancer_buffer_duration"))]
    #[default(default_session_balancer_buffer_duration())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_session_balancer_buffer_duration", with = "humantime_serde")
    )]
    pub balancer_minimum_surb_buffer_duration: Duration,

    /// How often the Exit reports its true SURB buffer level to the Entry, as an absolute
    /// correction of the Entry's dead-reckoned estimate. Without it, cumulative packet loss
    /// silently inflates the estimate until the Exit runs out of SURBs and can no longer
    /// send reply data.
    ///
    /// A report costs the Exit one SURB, so it is sent only to an Entry that has shown it runs a SURB
    /// balancer, by having sent a keep-alive (whether or not that keep-alive announces a target, but not a manual
    /// ping), and only while the Exit's own estimate of the SURBs it holds for the Session is above 0.
    ///
    /// Default is 15 seconds. Set to `null` to disable; minimum effective period is 1 second.
    #[validate(custom(function = "validate_surb_balance_notify_period"))]
    #[default(default_session_surb_balance_notify_period())]
    #[cfg_attr(
        feature = "serde",
        serde(
            default = "default_session_surb_balance_notify_period",
            with = "humantime_serde::option"
        )
    )]
    pub surb_balance_notify_period: Option<Duration>,

    /// How often the Exit reports its SURB buffer level while the Session's forward path is degraded.
    ///
    /// The Entry's dead-relayer verdict is corroborated by replies coming home after the relayer went
    /// quiet. When the forward path is dark, the data frames never reassemble at the Exit, so no echo
    /// reply goes out and the Exit's SURB-level report is the only reply left — at
    /// [`surb_balance_notify_period`](Self::surb_balance_notify_period), 15 s by default, the verdict
    /// waits 12 to 28 s for it instead of the ~11 s an intact path gives.
    ///
    /// While the Session has lost a frame within the last three seconds, or its frames stalled within
    /// them (segments of two frames arriving and neither completing for a second, which shows a dark
    /// forward path seconds before its first frame times out), its Entry has shown it reads the
    /// reports, and its SURB stock is above the keep-alive reserve, the Exit reports this often
    /// instead. The extra traffic is bounded by both: at most one SURB per report, never into the
    /// reserve, and the normal period resumes within three seconds and one poll of the last loss or stall. A
    /// Session that loses frames only occasionally therefore spends a few extra SURBs of its buffer
    /// around each loss and nothing otherwise.
    ///
    /// While the frames stall, the forward path is dark: the reports are all the Entry hears, and the Exit
    /// sends one every 100 ms, as long as this period is set (a fixed cadence, bounded by the same reserve).
    /// A Session of single-segment frames never stalls, so it only ever reports at this period.
    ///
    /// A Session for which the Exit has no announced SURB target (a `NoRateControl` Session, which runs no
    /// balancer on the Exit) never reports at this period; it keeps the normal one.
    ///
    /// The same holds on a PIX Session: its degraded reports stop at the keep-alive reserve too. PIX
    /// fill itself is unaffected by degradation and keeps its own reserve.
    ///
    /// Default is 1 second. Set to `null` to disable; minimum is 1 second, and a value at or above
    /// [`surb_balance_notify_period`](Self::surb_balance_notify_period) reports no faster, so it is
    /// treated as disabled.
    #[validate(custom(function = "validate_surb_degraded_notify_period"))]
    #[default(default_session_surb_degraded_notify_period())]
    #[cfg_attr(
        feature = "serde",
        serde(
            default = "default_session_surb_degraded_notify_period",
            with = "humantime_serde::option"
        )
    )]
    pub surb_degraded_notify_period: Option<Duration>,

    /// The longest period the Exit's SURB-level report backs off to on an idle Session.
    ///
    /// Each report costs the Exit a SURB, and a ticket on a multi-hop return path. While no data moves, PIX
    /// fill is off and the Session is not degraded, the period doubles from
    /// [`surb_balance_notify_period`](Self::surb_balance_notify_period) up to this value, after the first minute.
    /// Data in either direction resets it. Clamped to a quarter of [`idle_timeout`](Self::idle_timeout), because
    /// on an idle Session these reports keep the Entry's slot alive, and per Session to a quarter of the idle
    /// timeout the Entry announces. An Entry that announces none is assumed to use this node's.
    ///
    /// Default is 45 seconds. Set to `null` to disable; minimum is 1 second.
    #[validate(custom(function = "validate_surb_idle_notify_period"))]
    #[default(default_session_surb_idle_notify_period())]
    #[cfg_attr(
        feature = "serde",
        serde(
            default = "default_session_surb_idle_notify_period",
            with = "humantime_serde::option"
        )
    )]
    pub surb_idle_notify_period: Option<Duration>,

    /// Whether the Entry's SURB balancer tells the Exit its buffer target on its keep-alives.
    ///
    /// For a Session that announced a target, the Exit sizes the SURB ring from it, and widens the ring
    /// when a raised one arrives. A rate-controlled Exit also takes its balancer's set-point, its egress
    /// cap (`max_surbs_per_sec`) and the SURB reserve it holds back for its keep-alives from the target,
    /// and follows every change the Entry announces, lowered as well as raised.
    ///
    /// With this off, the Exit only knows the target announced at establishment, and no change to it
    /// is seen, lower or higher. A rate-controlled Exit then keeps its ring, balancer, egress cap and
    /// keep-alive reserve at the establishment target: an Entry that raises its target does not lift
    /// the Exit's egress cap or widen its ring, and one that lowers it to that reserve or below may
    /// leave the Exit holding its data back for good, waiting for a stock the Entry no longer keeps. A
    /// Session that announces no target at establishment, as an Entry without a SURB balancer or any
    /// `NoRateControl` Entry does, gets the full ring from the start, so turning this off costs it
    /// nothing. The Exit's SURB-level reports are unaffected: it recognises a balancing Entry by its
    /// balancer's keep-alives, flagged or not.
    ///
    /// Default is true.
    #[default(default_session_surb_target_notify())]
    #[cfg_attr(feature = "serde", serde(default = "default_session_surb_target_notify"))]
    pub surb_target_notify: bool,

    /// Whether Exits report the Session packets they received, and this node judges forward relayers
    /// from those receipts. Off, no receipts are asked for, sent or recorded.
    ///
    /// Default is true.
    #[default(default_session_forward_receipts())]
    #[cfg_attr(feature = "serde", serde(default = "default_session_forward_receipts"))]
    pub forward_receipts: bool,

    /// How many later frames may queue behind a missing one before the reassembler gives up on it
    /// and releases what it already has.
    ///
    /// Only applies to Sessions without retransmission, where a missing frame is never coming and
    /// waiting out the frame timeout cannot change the outcome — it only holds everything behind
    /// it. The right value tracks reordering depth (throughput × latency spread ÷ frame size), so
    /// a bulk-data Session and a control Session on the same node differ by orders of magnitude;
    /// an individual Session may override it.
    ///
    /// Default is 256. Set to `null` to disable the bound and wait out the frame timeout instead.
    #[default(default_session_max_frames_behind_gap())]
    #[cfg_attr(feature = "serde", serde(default = "default_session_max_frames_behind_gap"))]
    pub max_frames_behind_gap: Option<usize>,

    /// How many refusal replies the Exit sends to refused `StartSession`s, across all reasons.
    ///
    /// Each reply can cost the Exit a ticket while the request is free, so a flood of refused requests
    /// would otherwise drain its funds. A refusal that finds the budget spent gets no reply and the
    /// requester times out.
    ///
    /// Default is `{ burst: 32, refill_period: 1s }`; a `burst` of 0 never answers. Set to `null` to
    /// answer every refusal. The refill period must be at least 1 millisecond.
    #[validate(custom(function = "validate_refusal_reply_budget"))]
    #[default(default_session_refusal_reply_budget())]
    #[cfg_attr(feature = "serde", serde(default = "default_session_refusal_reply_budget"))]
    pub refusal_reply_budget: Option<RefusalReplyBudget>,

    /// Tag allocator partition configuration.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub tag_allocator: hopr_transport_tag_allocator::TagAllocatorConfig,
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hopr_protocol_pix::SHARE_EMISSION_WINDOW;
    use hopr_transport_session::{MAX_SSA_BATCH_SIZE, PIX_QUOTA_BYTES_PER_SHARE, SupervisorConfig};

    use super::*;

    /// The Exit computes the offered quota as `polys × (shares + surplus) × PIX_QUOTA_BYTES_PER_SHARE`
    /// and rejects the Session when neither that quota nor an allowed dynamic batch falls inside
    /// `quota_range`. The default batch ceiling is one, so an Entry running the default
    /// `PixGlobalConfig` must itself be acceptable to an Exit running the default
    /// `IncomingSessionPixConfig`, otherwise PIX cannot be used at all out of the box — and before
    /// both structs became `serde(default)` there was no way for an operator to fix it.
    ///
    /// The surplus is in that product, so this also guards the alias that gives the two crates one
    /// default surplus: if `additional_shares` and `hopr-protocol-pix`'s own default drift apart
    /// again, the quota computed here stops matching the one the range is anchored on.
    #[test]
    fn default_pix_dimensions_must_be_inside_default_incoming_quota_range() {
        let pix = PixGlobalConfig::default();
        let incoming = IncomingSessionPixConfig::default();

        let quota =
            pix.num_ssa_parts as u64 * (pix.ssa_part_size + pix.surplus_shares()) as u64 * PIX_QUOTA_BYTES_PER_SHARE;

        assert!(
            incoming.quota_range.contains(&quota),
            "default PIX quota {quota} is outside the default accepted range {:?} — every PIX session would be \
             rejected with UnacceptablePixParams",
            incoming.quota_range
        );

        // Both sides are derived from the same constants, so the range must be anchored exactly
        // at the nominal quota. Asserting the relationship rather than a literal keeps this test
        // correct if `PIX_QUOTA_BYTES_PER_SHARE` ever changes, while still failing loudly if the
        // range or the dimensions stop being derived from a shared source.
        assert_eq!(
            quota,
            *incoming.quota_range.end(),
            "the accepted range must be anchored at the nominal default quota"
        );
    }

    /// The probe share is reachable from a node's configuration file, rejects a value outside
    /// `0.0..=1.0`, and defaults when the file omits it. The behavioural side of the share lives
    /// with the scheduler in [`crate::output_priority`].
    #[test]
    fn output_priority_config_is_nested_and_validated() {
        assert!(HoprProtocolConfig::default().validate().is_ok());

        let rejected = HoprProtocolConfig {
            output_priority: crate::output_priority::OutputPriorityConfig {
                probe_share: 1.1,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            rejected.validate().is_err(),
            "a probe share above one must be rejected through the parent config"
        );

        let accepted = HoprProtocolConfig {
            output_priority: crate::output_priority::OutputPriorityConfig {
                probe_share: 0.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(accepted.validate().is_ok());
    }

    #[test]
    fn forward_receipts_should_be_on_by_default() {
        assert!(SessionGlobalConfig::default().forward_receipts);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn forward_receipts_should_be_optional_in_the_config() -> anyhow::Result<()> {
        let omitted: SessionGlobalConfig =
            serde_saphyr::from_str("idle_timeout: 3m\n").context("config without the setting must parse")?;
        assert!(omitted.forward_receipts);
        let off: SessionGlobalConfig =
            serde_saphyr::from_str("forward_receipts: false\n").context("config turning it off must parse")?;
        assert!(!off.forward_receipts);
        Ok(())
    }

    #[test]
    fn relayer_health_weight_must_be_finite_and_non_negative() {
        for weight in [0.0, 1.0, 2.5] {
            let config = HoprProtocolConfig {
                relayer_health_weight: weight,
                ..Default::default()
            };
            assert!(config.validate().is_ok(), "a weight of {weight} must be accepted");
        }
        for weight in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let config = HoprProtocolConfig {
                relayer_health_weight: weight,
                ..Default::default()
            };
            assert!(config.validate().is_err(), "a weight of {weight} must be rejected");
        }
    }

    #[test]
    fn default_pix_configs_must_validate() {
        PixGlobalConfig::default()
            .validate()
            .expect("default PixGlobalConfig must be valid");
        validate_incoming_session_pix_config(&IncomingSessionPixConfig::default())
            .expect("default IncomingSessionPixConfig must be valid");
        HoprProtocolConfig::default()
            .validate()
            .expect("default HoprProtocolConfig must be valid");
    }

    /// At the end of each emission-window block, every polynomial emits all of its surplus shares
    /// after it has already reached the reconstruction threshold.  None of those packets advances
    /// `useful_shares`, so the funded service gate must admit that whole run plus the first useful
    /// share of the next block.  Otherwise the gate parks the writer waiting for progress that only
    /// the parked writer can create.
    ///
    /// **The gate no longer counts `useful_shares`.** It counts every share the cycle accepts, via
    /// `SsaRecoveryProgress::shares_seen`, so the surplus run resets it exactly like the useful
    /// shares around it and the inequality this test used to assert — ceiling above
    /// `additional_shares × min(polys, window)` — constrains nothing. Sizing a static ceiling
    /// against the run was never sound anyway: the run's length comes from the dimensions negotiated
    /// per Session, and this value is fixed at config load.
    ///
    /// What is asserted instead is the shipping-default property the deferral path relies on: a
    /// polynomial's whole emission fits one peer deferral bucket, so no acknowledgement for it can
    /// ever be dropped for want of room. This is a *sufficient* condition for "never dropped", not a
    /// requirement — the bucket only holds shares that arrive before the cycle's commitments
    /// install, which is a prefix, so larger dimensions merely lose the guarantee rather than break.
    /// That is why it is asserted on the defaults here and not enforced in `validate`, where it
    /// would reject legitimate splits such as `4096 x 128`.
    ///
    /// The behavioural half of the original concern is pinned where it can actually be exercised:
    /// `a_surplus_only_snapshot_is_liveness_without_payment` in the supervisor, which drives a
    /// surplus-only run through the gate and the idle deadline.
    #[test]
    fn default_pix_emission_fits_one_deferral_bucket() {
        let cfg = HoprProtocolConfig::default();

        let emitted_per_poly = cfg.pix.ssa_part_size + cfg.pix.surplus_shares();
        assert!(
            emitted_per_poly <= hopr_protocol_pix::MAX_DEFERRED_ACKS_PER_POLYNOMIAL,
            "default emission of {emitted_per_poly} shares per polynomial should fit one deferral bucket ({}), so \
             that no acknowledgement can be dropped for want of room",
            hopr_protocol_pix::MAX_DEFERRED_ACKS_PER_POLYNOMIAL
        );

        // The ceiling still has to bound *something* — it is what stops an Entry consuming service
        // while returning nothing at all — so a zero would disable the anti-drip rule outright.
        assert!(
            cfg.incoming_session_pix_config.supervision.max_served_without_progress > 0,
            "the gate ceiling still bounds silence, and zero would disable it"
        );

        // The surplus run is quoted rather than bounded: it is what the block-structured emission
        // produces, and the liveness counter is what absorbs it.
        let surplus_run = cfg.pix.surplus_shares() as u64 * cfg.pix.num_ssa_parts.min(SHARE_EMISSION_WINDOW) as u64;
        assert_eq!(
            40_448, surplus_run,
            "the shipped dimensions produce a 40 448-packet run of non-useful shares (79 x a window of 512; it was 20 \
             224 at a window of 256). This is a tripwire on the product of three values rather than an invariant: if \
             it moves, one of `PixGlobalConfig::ssa_part_size` (or the surplus: `additional_shares`, or the default \
             an unset one resolves to), `PixGlobalConfig::num_ssa_parts`, or \
             `hopr_protocol_pix::SHARE_EMISSION_WINDOW` has changed. Re-derive the run, then re-check that nothing \
             has started keying liveness on useful shares again"
        );
    }

    /// The operator-facing mirror must round-trip to the protocol type it stands for.
    ///
    /// Both sides now read the same `SsaReconstructorConfig::DEFAULT_*` constants, so this is
    /// structurally true rather than merely observed — which is the point of asserting it. What the
    /// test actually guards is a future edit that replaces one of those references with a literal:
    /// the mirror would still compile, still validate, and quietly install a different Exit.
    ///
    /// The field *set* is guarded by the compiler instead — `From` is written exhaustively in both
    /// directions, so neither struct can grow a field the other lacks.
    #[test]
    fn pix_reconstructor_mirror_matches_the_protocol_defaults() {
        assert_eq!(
            SsaReconstructorConfig::default(),
            SsaReconstructorConfig::from(PixReconstructorConfig::default()),
            "the operator-facing mirror and the reconstructor it configures have drifted apart"
        );
    }

    /// The acknowledgement-budget floor named in this crate's operator documentation must be the
    /// one the protocol crate actually enforces.
    ///
    /// The doc comment above once said 16 MiB against a validated 25 600 B, from a floor lowered on
    /// one side only. A number written in prose cannot be checked by the compiler, so it gets
    /// checked here instead — the same lesson L20 recorded about a `SAFETY` comment quoting a
    /// constant it did not reference.
    #[test]
    fn the_documented_ack_budget_floor_is_the_enforced_one() {
        const DOCUMENTED_FLOOR: usize = 25_600;

        PixReconstructorConfig {
            max_ack_buffer_bytes: DOCUMENTED_FLOOR,
            ..Default::default()
        }
        .validate()
        .expect("the documented floor itself must be accepted");

        assert!(
            PixReconstructorConfig {
                max_ack_buffer_bytes: DOCUMENTED_FLOOR - 1,
                ..Default::default()
            }
            .validate()
            .is_err(),
            "one byte below the documented floor must be rejected — the prose and the validator have drifted"
        );
    }

    /// The dimensions are bounded field by field and by nothing else, so every corner of the box the
    /// ranges describe must validate.
    ///
    /// The product used to be capped as well, at 4× the profiled operating point, on the premise
    /// that the peer Exit's `quota_range` refusal arrives after this node has generated the cycle. It
    /// arrives at Session initiation, and this node generates a cycle only when the Exit asks for one,
    /// so the product is this node's own cost and price and the Exit is where it is bounded.
    #[test]
    fn every_corner_of_the_pix_dimension_ranges_validates() -> anyhow::Result<()> {
        for num_ssa_parts in [8usize, 16192] {
            for ssa_part_size in [2usize, 255] {
                for additional_shares in [None, Some(0usize), Some(255)] {
                    PixGlobalConfig {
                        num_ssa_parts,
                        ssa_part_size,
                        additional_shares,
                        ..Default::default()
                    }
                    .validate()
                    .with_context(|| {
                        format!("{num_ssa_parts} x ({ssa_part_size} + {additional_shares:?}) must be accepted")
                    })?;
                }
            }
        }
        Ok(())
    }

    /// The fill-off deadline floor is a figure in packets, so no packet or segment size can move it.
    /// Changing it is a policy decision, and this is where that decision shows up.
    #[test]
    fn the_assumed_session_rate_is_stated_in_packets() {
        assert_eq!(MAX_ASSUMED_SESSION_PACKET_RATE, 5000);
    }

    /// The default recovery deadline must leave a cycle at the widest accepted quota time to
    /// complete, both with fill and without it.
    ///
    /// Full emission is the right count here because it is what `quota_range` prices.
    #[test]
    fn default_recovery_deadline_must_cover_a_whole_cycle_at_the_accepted_quota() -> anyhow::Result<()> {
        let cfg = IncomingSessionPixConfig::default();
        validate_incoming_session_pix_config(&cfg).context("the shipping default must validate")?;

        let without_fill = IncomingSessionPixConfig {
            supervision: SupervisorConfig {
                fill: hopr_transport_session::PixFillConfig {
                    enabled: false,
                    ..cfg.supervision.fill.clone()
                },
                ..cfg.supervision.clone()
            },
            ..cfg
        };
        validate_incoming_session_pix_config(&without_fill)
            .context("the shipping deadline must also clear the fill-off floor")?;
        Ok(())
    }

    /// Without fill, a deadline is refused only when even a Session at the fastest assumed rate
    /// could not finish a cycle of the widest accepted quota inside it.
    #[test]
    fn without_fill_a_deadline_below_one_cycle_at_the_assumed_rate_is_rejected() -> anyhow::Result<()> {
        let with_deadline = |max_recovery_time: Duration| IncomingSessionPixConfig {
            supervision: SupervisorConfig {
                max_recovery_time,
                fill: hopr_transport_session::PixFillConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let packets = *IncomingSessionPixConfig::default().quota_range.end() / PIX_QUOTA_BYTES_PER_SHARE;
        let needed = Duration::from_secs(packets.div_ceil(MAX_ASSUMED_SESSION_PACKET_RATE));

        validate_incoming_session_pix_config(&with_deadline(needed))
            .context("a deadline of exactly one cycle at the assumed rate must be accepted")?;
        assert!(
            validate_incoming_session_pix_config(&with_deadline(needed - Duration::from_nanos(1))).is_err(),
            "a deadline a nanosecond short of {needed:?} must be refused"
        );
        Ok(())
    }

    /// The fill rate a cycle of the widest default quota needs to finish inside `max_recovery_time`,
    /// by the planner's own arithmetic at the default fractions.
    fn default_fill_rate_needed_within(max_recovery_time: Duration) -> u64 {
        let packets = *IncomingSessionPixConfig::default().quota_range.end() / PIX_QUOTA_BYTES_PER_SHARE;
        let fill = hopr_transport_session::PixFillConfig::default();
        let horizon = max_recovery_time.mul_f64(fill.finish_fraction);
        (packets as f64 * (1.0 + fill.loss_margin) / horizon.as_secs_f64()).ceil() as u64
    }

    /// The deadline below which no Session could finish a cycle of the widest default quota.
    fn default_fill_off_floor() -> Duration {
        let packets = *IncomingSessionPixConfig::default().quota_range.end() / PIX_QUOTA_BYTES_PER_SHARE;
        Duration::from_secs(packets.div_ceil(MAX_ASSUMED_SESSION_PACKET_RATE))
    }

    /// With fill enabled, the deadline is judged at `fill.max_rate`: it is the fill ceiling, not the
    /// fill-off floor, that decides.
    #[test]
    fn with_fill_the_deadline_is_judged_at_the_fill_ceiling() -> anyhow::Result<()> {
        let max_recovery_time = default_fill_off_floor() * 4;
        let needed_rate = default_fill_rate_needed_within(max_recovery_time);
        assert!(
            needed_rate <= MAX_ASSUMED_SESSION_PACKET_RATE,
            "test case must need no more than the assumed Session rate, needs {needed_rate}"
        );

        let with_ceiling = |max_rate: u64| -> anyhow::Result<IncomingSessionPixConfig> {
            Ok(IncomingSessionPixConfig {
                supervision: SupervisorConfig {
                    max_recovery_time,
                    fill: hopr_transport_session::PixFillConfig {
                        max_rate: u32::try_from(max_rate)?,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            })
        };

        validate_incoming_session_pix_config(&with_ceiling(needed_rate)?)
            .context("a ceiling that finishes the cycle in time must be accepted")?;
        assert!(
            validate_incoming_session_pix_config(&with_ceiling(needed_rate - 1)?).is_err(),
            "a ceiling one packet/s short of {needed_rate} must be refused"
        );
        Ok(())
    }

    /// But a fill ceiling above the fastest rate a Session is assumed to carry buys no shorter
    /// deadline, because fill that fast could not finish a cycle any sooner.
    #[test]
    fn a_fill_ceiling_above_the_assumed_session_rate_buys_no_shorter_deadline() -> anyhow::Result<()> {
        // `MAX_FILL_RATE`, the largest ceiling `validate_pix_supervision` accepts.
        const LARGEST_LEGAL_FILL_RATE: u32 = 10_000;
        let with_deadline = |max_recovery_time: Duration| IncomingSessionPixConfig {
            supervision: SupervisorConfig {
                max_recovery_time,
                fill: hopr_transport_session::PixFillConfig {
                    max_rate: LARGEST_LEGAL_FILL_RATE,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };

        let too_short = default_fill_off_floor();
        let needed_rate = default_fill_rate_needed_within(too_short);
        assert!(
            needed_rate > MAX_ASSUMED_SESSION_PACKET_RATE && needed_rate <= u64::from(LARGEST_LEGAL_FILL_RATE),
            "test case must need more than the assumed Session rate but no more than the ceiling, needs {needed_rate}"
        );
        assert!(
            validate_incoming_session_pix_config(&with_deadline(too_short)).is_err(),
            "a deadline that needs {needed_rate} packets/s of fill must be refused despite the ceiling allowing it"
        );

        let long_enough = too_short * 2;
        assert!(
            default_fill_rate_needed_within(long_enough) <= MAX_ASSUMED_SESSION_PACKET_RATE,
            "test case must need no more than the assumed Session rate"
        );
        validate_incoming_session_pix_config(&with_deadline(long_enough))
            .context("a deadline within the assumed Session rate must be accepted")?;
        Ok(())
    }

    /// The fill ceiling must clear the rate the widest accepted quota actually needs.
    ///
    /// Fill exists to complete funded cycles that the application will not, and a ceiling below the
    /// requirement is a filler that runs flat out and still strands the deposit. The failure is
    /// invisible without this check: every individual value validates, the rate gauge sits pinned at
    /// the cap, and the only symptom is a cycle closing on `RecoveryDeadline` four hours later.
    ///
    /// The floor is the planner's own arithmetic taken at the moment fill starts — the whole cycle
    /// remaining, spread over `finish_fraction` of `max_recovery_time`, plus the loss margin —
    /// recomputed here rather than shared with the validator, so a change to either has to be
    /// restated.
    #[test]
    fn a_fill_ceiling_below_the_widest_accepted_quota_is_rejected() {
        let cfg = IncomingSessionPixConfig::default();
        let packets = *cfg.quota_range.end() / PIX_QUOTA_BYTES_PER_SHARE;
        let horizon = cfg
            .supervision
            .max_recovery_time
            .mul_f64(cfg.supervision.fill.finish_fraction);
        let floor = (packets as f64 * (1.0 + cfg.supervision.fill.loss_margin) / horizon.as_secs_f64()).ceil() as u32;

        assert!(
            cfg.supervision.fill.max_rate >= floor,
            "the shipping default ceiling ({}) must clear the {floor} packets/s its own quota range needs",
            cfg.supervision.fill.max_rate
        );
        validate_incoming_session_pix_config(&cfg).expect("the shipping default must validate");

        let starved = IncomingSessionPixConfig {
            supervision: SupervisorConfig {
                fill: hopr_transport_session::PixFillConfig {
                    max_rate: floor - 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            validate_incoming_session_pix_config(&starved).is_err(),
            "a ceiling one packet/s short of the requirement must be refused"
        );

        // And an Exit that has turned fill off is not held to a bound nothing reads: it has chosen
        // the pre-fill behaviour, where an idle cycle simply strands.
        let disabled = IncomingSessionPixConfig {
            supervision: SupervisorConfig {
                fill: hopr_transport_session::PixFillConfig {
                    enabled: false,
                    max_rate: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        validate_incoming_session_pix_config(&disabled)
            .expect("a disabled filler must not be judged against a rate it will never use");
    }

    /// The live-cycle budget must admit at least one Session at the widest quota this Exit accepts.
    ///
    /// Otherwise the Exit advertises a `quota_range` whose top it will always refuse for want of
    /// memory, and the peer sees only a `NoSlotsAvailable` it cannot attribute to a dimension it
    /// chose. Deliberately *one* Session: the whole reason this budget exists is that the product
    /// with `maximum_managed_sessions` is a number no node holds, so checking that product here
    /// would only ever reject the shipping defaults.
    #[test]
    fn a_live_cycle_budget_too_small_for_the_accepted_quota_is_rejected() {
        let cfg = IncomingSessionPixConfig::default();
        let widest = hopr_transport_session::max_cycle_budget_for_quota(
            *cfg.quota_range.end(),
            cfg.supervision.ssas_per_request,
        );

        assert!(
            cfg.max_live_cycle_bytes >= widest,
            "the shipping default budget ({}) must admit one session at the top of its own quota range ({widest})",
            cfg.max_live_cycle_bytes
        );
        validate_incoming_session_pix_config(&cfg).expect("the shipping default must validate");

        let starved = IncomingSessionPixConfig {
            max_live_cycle_bytes: widest - 1,
            ..Default::default()
        };
        assert!(
            validate_incoming_session_pix_config(&starved).is_err(),
            "a budget one byte short of a single session must be refused"
        );

        // The other way round: the operator asked for more cycles per request. This rather than a
        // widened `quota_range`, because widening the quota does *not* scale the reservation without
        // limit — `MAX_POLYS_PER_SSA` caps the polynomial count, so past a point a larger quota only
        // buys a bigger threshold. The batch size has no such ceiling below `MAX_SSA_BATCH_SIZE`,
        // and it multiplies the whole figure.
        //
        // Measured against the single-cycle figure rather than the shipping default, because the
        // multiplication is the invariant and whether 3 GiB happens to be exceeded is not: at
        // `MAX_SSA_BATCH_SIZE` the default budget covers the whole legal range, so a batched config
        // left on the default would validate and prove nothing.
        let batched = IncomingSessionPixConfig {
            max_live_cycle_bytes: widest,
            supervision: SupervisorConfig {
                ssas_per_request: hopr_transport_session::MAX_SSA_BATCH_SIZE,
                ..cfg.supervision.clone()
            },
            ..cfg.clone()
        };
        assert!(
            validate_incoming_session_pix_config(&batched).is_err(),
            "a batch of {} live cycles per session needs a budget raised past the {widest} one cycle needs",
            hopr_transport_session::MAX_SSA_BATCH_SIZE
        );
    }

    /// The default resume window is longer than a short idle timeout, which must not stop a node from
    /// starting: the session manager caps the window instead.
    #[test]
    fn a_short_session_idle_timeout_does_not_invalidate_the_default_resume_window() {
        for idle_timeout in [
            Duration::from_millis(2500),
            Duration::from_secs(20),
            Duration::from_secs(60),
        ] {
            let cfg = HoprProtocolConfig {
                session: SessionGlobalConfig {
                    idle_timeout,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(
                Duration::from_secs(60) >= idle_timeout / 2,
                "the default window is above the cap at {idle_timeout:?}"
            );
            cfg.validate()
                .unwrap_or_else(|error| panic!("an idle timeout of {idle_timeout:?} must validate: {error}"));
        }
    }

    #[test]
    fn return_relayer_silence_defaults_are_valid_and_checked() {
        let cfg = ReturnRelayerSilenceConfig::default();
        assert!(cfg.enabled);
        assert_eq!(
            Duration::from_secs(3),
            cfg.notice_wait,
            "the wait for a notice defaults to 3 s"
        );
        assert!(
            cfg.keep_generation_when_covered,
            "the Entry keeps the generation when covered by default"
        );
        assert_eq!(
            (cfg.tick, cfg.silence_after, cfg.ack_grace, cfg.min_unacked),
            (
                Duration::from_millis(250),
                Duration::from_secs(2),
                Duration::from_millis(500),
                16
            )
        );
        assert!(cfg.validate().is_ok());
        assert!(HoprProtocolConfig::default().validate().is_ok());

        // A grace of exactly one tick is the least.
        assert!(
            ReturnRelayerSilenceConfig {
                ack_grace: cfg.tick,
                ..cfg
            }
            .validate()
            .is_ok()
        );

        // Exactly 1000 ticks per ack_grace is the limit (the history of a peer spans the grace).
        for (ack_grace, ok) in [(Duration::from_secs(10), true), (Duration::from_millis(10_001), false)] {
            let cfg = ReturnRelayerSilenceConfig {
                tick: Duration::from_millis(10),
                silence_after: Duration::from_secs(30),
                ack_grace,
                ..cfg
            };
            assert_eq!(cfg.validate().is_ok(), ok, "{cfg:?}");
        }

        let invalid = [
            ReturnRelayerSilenceConfig {
                ack_grace: cfg.silence_after,
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                tick: Duration::from_secs(3),
                ..cfg
            },
            // A grace below one tick.
            ReturnRelayerSilenceConfig {
                ack_grace: Duration::from_millis(249),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                tick: Duration::ZERO,
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                silence_after: Duration::from_secs(61),
                ..cfg
            },
            ReturnRelayerSilenceConfig { min_unacked: 0, ..cfg },
            ReturnRelayerSilenceConfig {
                notice_wait: MAX_RETURN_RELAYER_NOTICE_WAIT + Duration::from_millis(1),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                hold: MAX_RETURN_RELAYER_HOLD + Duration::from_millis(1),
                ..cfg
            },
            // Not shorter than `hold` (the other bounds are met: backoff 5 s, set-aside 10 s).
            ReturnRelayerSilenceConfig {
                hold: Duration::from_secs(10),
                set_aside_max: Duration::from_secs(10),
                probe_backoff_max: Duration::from_secs(5),
                ..cfg
            },
            // 1100 samples per peer.
            ReturnRelayerSilenceConfig {
                tick: Duration::from_millis(10),
                silence_after: Duration::from_secs(60),
                ack_grace: Duration::from_secs(11),
                ..cfg
            },
        ];
        for cfg in invalid {
            assert!(cfg.validate().is_err(), "{cfg:?} must be rejected");
        }
        assert_eq!(Duration::from_secs(10), cfg.hold, "the hold defaults to 10 s");
        for hold in [Duration::ZERO, MAX_RETURN_RELAYER_HOLD] {
            assert!(
                ReturnRelayerSilenceConfig { hold, ..cfg }.validate().is_ok(),
                "a hold of {hold:?} is allowed"
            );
        }
        for notice_wait in [Duration::ZERO, MAX_RETURN_RELAYER_NOTICE_WAIT] {
            assert!(
                ReturnRelayerSilenceConfig { notice_wait, ..cfg }.validate().is_ok(),
                "a notice wait of {notice_wait:?} is allowed"
            );
        }

        let nested = HoprProtocolConfig {
            return_relayer_silence: ReturnRelayerSilenceConfig { min_unacked: 0, ..cfg },
            ..Default::default()
        };
        assert!(nested.validate().is_err(), "the parent must validate the nested config");
    }

    #[test]
    fn return_relayer_set_aside_defaults_and_validation() {
        let cfg = ReturnRelayerSilenceConfig::default();
        assert!(cfg.set_aside);
        assert_eq!(
            (
                cfg.probe_backoff_initial,
                cfg.probe_backoff_max,
                cfg.cooldown,
                cfg.set_aside_max
            ),
            (
                Duration::from_secs(2),
                Duration::from_secs(25),
                Duration::from_secs(30),
                Duration::from_secs(600)
            )
        );

        let secs = Duration::from_secs;
        let valid = [
            // 2 * 29 + 2 = 60 s: exactly the idle retention of 60 s.
            ReturnRelayerSilenceConfig {
                probe_backoff_max: secs(29),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                probe_backoff_initial: secs(5),
                probe_backoff_max: secs(5),
                ..cfg
            },
            // A longer silence_after lengthens the retention (3 * 40 s) and with it the room.
            ReturnRelayerSilenceConfig {
                silence_after: secs(40),
                tick: secs(1),
                ack_grace: secs(1),
                probe_backoff_max: secs(59),
                set_aside_max: secs(3600),
                ..cfg
            },
            // Shadow mode probes nothing, so the cap is not checked against the retention.
            ReturnRelayerSilenceConfig {
                set_aside: false,
                probe_backoff_max: secs(300),
                ..cfg
            },
        ];
        for cfg in valid {
            assert!(cfg.validate().is_ok(), "{cfg:?} must validate");
        }
        let invalid = [
            ReturnRelayerSilenceConfig {
                probe_backoff_initial: secs(26),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                probe_backoff_max: Duration::from_millis(1999),
                ..cfg
            },
            // 2 * 29.001 + 2 > 60 s: no margin of one initial wait.
            ReturnRelayerSilenceConfig {
                probe_backoff_max: Duration::from_millis(29_001),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                probe_backoff_initial: Duration::ZERO,
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                cooldown: Duration::ZERO,
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                cooldown: secs(601),
                ..cfg
            },
            // The expiry is not shorter than the longest probe wait, and at most a day.
            ReturnRelayerSilenceConfig {
                set_aside_max: secs(24),
                ..cfg
            },
            ReturnRelayerSilenceConfig {
                set_aside_max: secs(24 * 3600 + 1),
                ..cfg
            },
        ];
        for cfg in invalid {
            assert!(cfg.validate().is_err(), "{cfg:?} must be rejected");
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn return_relayer_set_aside_is_configurable() -> anyhow::Result<()> {
        let cfg: ReturnRelayerSilenceConfig =
            serde_saphyr::from_str("set_aside: false\ncooldown: 1m\nprobe_backoff_initial: 500ms\nset_aside_max: 1h\n")
                .context("a partial block must parse")?;
        assert!(!cfg.set_aside);
        assert_eq!(Duration::from_secs(60), cfg.cooldown);
        assert_eq!(Duration::from_millis(500), cfg.probe_backoff_initial);
        assert_eq!(DEFAULT_RETURN_RELAYER_PROBE_BACKOFF_MAX, cfg.probe_backoff_max);
        assert_eq!(Duration::from_secs(3600), cfg.set_aside_max);
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn return_relayer_silence_is_configurable_in_humantime() -> anyhow::Result<()> {
        let cfg: ReturnRelayerSilenceConfig =
            serde_saphyr::from_str("silence_after: 3s\nack_grace: 1s\n").context("a partial block must parse")?;
        assert_eq!(Duration::from_secs(3), cfg.silence_after);
        assert_eq!(DEFAULT_RETURN_RELAYER_SILENCE_TICK, cfg.tick);
        assert!(cfg.validate().is_ok());
        Ok(())
    }

    #[test]
    fn the_pix_resume_window_defaults_to_a_minute() {
        assert_eq!(
            Duration::from_secs(60),
            IncomingSessionPixConfig::default().resume_window
        );
    }

    /// `resume_window` is settable from a configuration file, in humantime.
    #[cfg(feature = "serde")]
    #[test]
    fn the_pix_resume_window_is_configurable() -> anyhow::Result<()> {
        let cfg: IncomingSessionPixConfig =
            serde_saphyr::from_str("resume_window: 2m\n").context("config with a resume window must parse")?;
        assert_eq!(Duration::from_secs(120), cfg.resume_window);

        let disabled: IncomingSessionPixConfig =
            serde_saphyr::from_str("resume_window: 0s\n").context("a zero window must parse")?;
        assert_eq!(Duration::ZERO, disabled.resume_window);

        let omitted: IncomingSessionPixConfig =
            serde_saphyr::from_str("enforce_pix: true\n").context("config without the setting must parse")?;
        assert_eq!(Duration::from_secs(60), omitted.resume_window);
        Ok(())
    }

    // The reversed range is the point of the test: `quota_range` is operator-settable, so an
    // inverted range is reachable from a config file and must be rejected by validation rather
    // than silently matching nothing.
    #[allow(clippy::reversed_empty_ranges)]
    #[test]
    fn empty_pix_quota_range_is_rejected() {
        let cfg = IncomingSessionPixConfig {
            quota_range: 100..=10,
            ..Default::default()
        };
        assert!(validate_incoming_session_pix_config(&cfg).is_err());

        let cfg = HoprProtocolConfig {
            incoming_session_pix_config: IncomingSessionPixConfig {
                quota_range: 100..=10,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    /// The Entry's `surb_target_notify` is reachable from a node's configuration file, and a file that
    /// predates it keeps the behaviour the Entry always had.
    #[cfg(feature = "serde")]
    #[test]
    fn surb_target_notify_is_configurable_and_on_by_default() -> anyhow::Result<()> {
        assert!(SessionGlobalConfig::default().surb_target_notify);

        let omitted: SessionGlobalConfig =
            serde_saphyr::from_str("idle_timeout: 3m\n").context("config without the setting must parse")?;
        assert!(
            omitted.surb_target_notify,
            "a configuration that does not name the setting must announce the target, as it always did"
        );

        let off: SessionGlobalConfig =
            serde_saphyr::from_str("surb_target_notify: false\n").context("config turning it off must parse")?;
        assert!(!off.surb_target_notify);

        let on: SessionGlobalConfig =
            serde_saphyr::from_str("surb_target_notify: true\n").context("config turning it on must parse")?;
        assert!(on.surb_target_notify);
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn path_planner_weights_are_reachable_from_serialized_config() {
        let json = r#"{
            "path_planner": {
                "latency_halflife": "250ms",
                "capacity_reference": 5000,
                "edge_penalty": 0.8,
                "return_path_weight_temper": 0.25
            }
        }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("path planner weights must deserialize");
        let planner = cfg.path_planner;
        let defaults = crate::path::PathPlannerConfig::default();

        assert_eq!(Duration::from_millis(250), planner.latency_halflife);
        assert_eq!(5000, planner.capacity_reference);
        assert_eq!(0.8, planner.edge_penalty);
        assert_eq!(0.25, planner.return_path_weight_temper);
        assert_eq!(
            defaults.min_ack_rate, planner.min_ack_rate,
            "unspecified planner fields must keep their defaults"
        );
        assert_eq!(defaults.cache_ttl, planner.cache_ttl);
        assert!(cfg.validate().is_ok());

        let bad_temper = r#"{ "path_planner": { "return_path_weight_temper": 1.5 } }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(bad_temper).expect("it parses; validation rejects it");
        assert!(cfg.validate().is_err(), "an out-of-range temper must fail validation");

        let typo = r#"{ "path_planner": { "latency_halflif": "250ms" } }"#;
        assert!(
            serde_json::from_str::<HoprProtocolConfig>(typo).is_err(),
            "a misspelled planner key must be rejected, not silently ignored"
        );

        let round_trip: HoprProtocolConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).expect("serialize")).expect("round trip");
        assert_eq!(cfg, round_trip);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn pix_configs_are_reachable_from_serialized_config() {
        // Regression guard: these fields used to be `serde(skip)`, which pinned them to their
        // defaults and made PIX unconfigurable. The supervision block is checked here too, since
        // `deny_unknown_fields` on both levels means a rename on either side fails this loudly
        // rather than silently ignoring an operator's setting.
        let json = r#"{
            "pix": { "num_ssa_parts": 2048 },
            "incoming_session_pix_config": {
                "enforce_pix": true,
                "supervision": { "max_deposit_wait": "90s" }
            }
        }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("PIX config must deserialize");

        assert_eq!(2048, cfg.pix.num_ssa_parts);
        // Container-level `serde(default)` keeps unspecified fields at their defaults.
        assert_eq!(
            PixGlobalConfig::default().ssa_part_size,
            cfg.pix.ssa_part_size,
            "unspecified PIX fields must fall back to their defaults"
        );
        assert!(cfg.incoming_session_pix_config.enforce_pix);
        assert_eq!(
            Duration::from_secs(90),
            cfg.incoming_session_pix_config.supervision.max_deposit_wait
        );
        assert_eq!(
            hopr_transport_session::SupervisorConfig::default().max_recovery_time,
            cfg.incoming_session_pix_config.supervision.max_recovery_time,
            "unspecified supervision fields must fall back to their defaults"
        );
        assert!(
            cfg.incoming_session_pix_config.supervision.allow_dynamic_ssa_batches,
            "omitting allow_dynamic_ssa_batches must retain its true default"
        );
        assert_eq!(
            IncomingSessionPixConfig::default().quota_range,
            cfg.incoming_session_pix_config.quota_range
        );

        // The fill block is nested inside a `deny_unknown_fields` struct, so it has to carry its own
        // `serde(default)` for a node configuration written before fill existed to keep loading —
        // and partial specification must work, or an operator raising the ceiling would have to
        // restate the heartbeat, the fractions and the reserve alongside it.
        assert_eq!(
            hopr_transport_session::PixFillConfig::default(),
            cfg.incoming_session_pix_config.supervision.fill,
            "a config that names no fill block must get the shipped one"
        );
        let json = r#"{
            "incoming_session_pix_config": {
                "supervision": { "fill": { "max_rate": 500 } }
            }
        }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("a partial fill block must deserialize");
        let fill = &cfg.incoming_session_pix_config.supervision.fill;
        assert_eq!(500, fill.max_rate);
        assert_eq!(
            hopr_transport_session::PixFillConfig::default().heartbeat,
            fill.heartbeat,
            "unspecified fill fields must fall back to their defaults"
        );
        assert!(fill.enabled, "omitting `enabled` must retain its true default");

        // Both SSA batch knobs and the fixed-mode opt-out must be settable from a config file too.
        // Raising the Exit's ceiling past the Entry's is a silently fatal misconfiguration, and an
        // operator who needs the old exact-batch policy must be able to select it explicitly.
        let json = r#"{
            "pix": { "max_ssas_per_request": 5 },
            "incoming_session_pix_config": {
                "supervision": {
                    "ssas_per_request": 5,
                    "allow_dynamic_ssa_batches": false
                }
            }
        }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("SSA batch config must deserialize");
        assert_eq!(5, cfg.pix.max_ssas_per_request);
        assert_eq!(5, cfg.incoming_session_pix_config.supervision.ssas_per_request);
        assert!(!cfg.incoming_session_pix_config.supervision.allow_dynamic_ssa_batches);
        cfg.validate().expect("a matched pair of batch knobs must validate");

        // Same defect one struct down: every Exit-side reconstructor dial used to be unreachable
        // because both production constructors took `SsaReconstructorConfig::default()`. The
        // durations must come through `humantime_serde` rather than as a struct of secs/nanos.
        //
        // `tombstone_retention_window` is raised in the same document because it has to be: the
        // supervisor must outlive the reconstructor's ack window, and 45 s of ack window against the
        // default 30 s tombstone is the conflict `validate_pix_supervision_pairing` exists to
        // reject. Setting one without the other is what an operator must not be able to do quietly,
        // so this doubles as the round trip proving both halves are reachable from one file.
        let json = r#"{
            "pix": { "reconstructor": { "max_ack_await_time": "45s", "max_tracked_peers": 500 } },
            "incoming_session_pix_config": { "supervision": { "tombstone_retention_window": "60s" } }
        }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("reconstructor config must deserialize");
        assert_eq!(Duration::from_secs(45), cfg.pix.reconstructor.max_ack_await_time);
        assert_eq!(500, cfg.pix.reconstructor.max_tracked_peers);
        assert_eq!(
            PixReconstructorConfig::default().unused_verifier_lifetime,
            cfg.pix.reconstructor.unused_verifier_lifetime,
            "unspecified reconstructor fields must fall back to their defaults"
        );
        cfg.validate().expect("a narrowed reconstructor must validate");

        // And the pairing is enforced, not merely satisfiable: the same reconstructor without the
        // matching supervision key is rejected.
        let unpaired = r#"{ "pix": { "reconstructor": { "max_ack_await_time": "45s" } } }"#;
        let unpaired: HoprProtocolConfig = serde_json::from_str(unpaired).expect("must deserialize");
        assert!(
            unpaired.validate().is_err(),
            "a 45 s ack window against the default 30 s tombstone must be rejected, not silently accepted against the \
             reconstructor defaults the node no longer uses"
        );

        // And it must reach the reconstructor, not merely parse: the conversion is what the two
        // production constructors consume.
        assert_eq!(
            Duration::from_secs(45),
            SsaReconstructorConfig::from(cfg.pix.reconstructor).max_ack_await_time
        );

        // An unset surplus must derive from the configured dimensions, not fall to zero. This is the
        // one field whose `serde(default)` cannot express its own default, so "absent" and "zero"
        // are the two readings that must not be confused — zero surplus is legal and means no loss
        // tolerance at all. 48 rather than the deployed 32, so that a derivation that only ever
        // returned the deployed default would be caught.
        let json = r#"{ "pix": { "ssa_part_size": 48 } }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("PIX dimensions must deserialize");
        assert_eq!(None, cfg.pix.additional_shares, "the field itself stays unset");
        assert_eq!(
            103,
            cfg.pix.surplus_shares(),
            "and resolves to the derivation at 4096 x 48"
        );

        let json = r#"{ "pix": { "ssa_part_size": 32, "additional_shares": 30 } }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("an explicit surplus must deserialize");
        assert_eq!(30, cfg.pix.surplus_shares(), "an explicit surplus is passed through");

        // A surplus above the threshold is legal now: the ratio a path needs falls as the threshold
        // rises, so the old `surplus <= threshold` rule was tightest where the requirement was
        // largest. 65 against 16 is a real choice, not a typo, and only the wire byte bounds it.
        let json = r#"{ "pix": { "ssa_part_size": 16, "additional_shares": 65 } }"#;
        let cfg: HoprProtocolConfig = serde_json::from_str(json).expect("it parses; validation is what rejects it");
        assert!(
            cfg.validate().is_ok(),
            "a surplus above the threshold must be accepted — only the wire byte bounds it"
        );
    }

    /// The surplus has exactly one upper bound: the byte the wire gives it.
    ///
    /// `range(max = 255)` is that byte. It used to be joined by a schema check capping the surplus
    /// at the threshold — "insurance must not cost more than the payload it insures" — and that rule
    /// was wrong, because the ratio a path needs *falls* as the threshold rises. See the note above
    /// `SsaGeneratorConfig` in `hopr-protocol-pix` for the derivation.
    ///
    /// The `range` attribute is asserted because one on an `Option` is not obviously live: the crate
    /// has no other instance of one, and an attribute that silently validated nothing would look
    /// exactly like this one. It does fire — validator 0.21 unwraps the `Option` — and this is what
    /// would notice if that changed.
    #[test]
    fn the_surplus_is_bounded_only_by_the_wire_byte() {
        // A surplus that covers a 50 % share loss at a low threshold, which the previous
        // `surplus <= threshold` rule rejected outright. At threshold 32 a cycle needs 81 surplus
        // shares to survive half its shares going missing, and the old bound refused anything above
        // 32.
        for (ssa_part_size, additional_shares) in [(32usize, 81usize), (16, 54), (64, 128), (64, 255)] {
            let cfg = PixGlobalConfig {
                ssa_part_size,
                additional_shares: Some(additional_shares),
                ..Default::default()
            };
            cfg.validate().unwrap_or_else(|e| {
                panic!("threshold {ssa_part_size} with surplus {additional_shares} must be admissible: {e}")
            });
        }

        // The field's own byte range: a value that cannot fit the `PixParams` byte must be refused
        // by the field range, which fires through the `Option` rather than only via a schema check.
        let past_the_wire_byte = PixGlobalConfig {
            ssa_part_size: 64,
            additional_shares: Some(256),
            ..Default::default()
        };
        let errors = past_the_wire_byte
            .validate()
            .expect_err("a surplus that cannot fit the PixParams byte must be rejected");
        assert!(
            errors.field_errors().contains_key("additional_shares"),
            "the field range must fire through the Option, not only a schema check"
        );
    }

    /// The derived surplus tracks the configured split, which is the whole point of deriving it.
    ///
    /// It depends on both dimensions — the cycle recovers only if every one of `num_ssa_parts`
    /// polynomials does — so both have to reach `default_surplus_for`, and the deployed split has to
    /// land on the deployed constant rather than be special-cased onto it. A special case is what
    /// this used to be, and it made the derived value a cliff: 50 % loss tolerance at
    /// `ssa_part_size` 32 and ~3 % one share either side of it.
    #[test]
    fn the_derived_surplus_follows_the_configured_split() {
        for ssa_part_size in 2usize..=255 {
            let cfg = PixGlobalConfig {
                num_ssa_parts: 8,
                ssa_part_size,
                ..Default::default()
            };
            let surplus = cfg.surplus_shares();
            assert_eq!(
                hopr_protocol_pix::default_surplus_for(8, ssa_part_size as u8) as usize,
                surplus
            );
            assert!(
                surplus > 0,
                "ssa_part_size {ssa_part_size} derives no surplus, i.e. no loss tolerance at all"
            );
            assert!(
                cfg.validate().is_ok(),
                "a derived surplus must never fail the bound it is derived under"
            );
        }

        // No cliff: at the deployed polynomial count the surplus never falls as the threshold rises,
        // and in particular not either side of the deployed threshold.
        let at = |num_ssa_parts: usize, ssa_part_size: usize| {
            PixGlobalConfig {
                num_ssa_parts,
                ssa_part_size,
                ..Default::default()
            }
            .surplus_shares()
        };
        let polys = DEFAULT_PIX_POLYS_PER_SSA as usize;
        for ssa_part_size in 3usize..=255 {
            assert!(
                at(polys, ssa_part_size) >= at(polys, ssa_part_size - 1),
                "the derived surplus falls from ssa_part_size {} to {ssa_part_size}",
                ssa_part_size - 1
            );
        }

        // The polynomial count reaches the derivation too: more polynomials, more for every one of
        // them to survive.
        assert!(at(8192, 32) > at(4096, 32), "the surplus must grow with num_ssa_parts");

        // And the deployed split resolves to the deployed constant by derivation, not by fiat.
        assert_eq!(
            hopr_protocol_pix::DEFAULT_SURPLUS_SHARES as usize,
            PixGlobalConfig::default().surplus_shares(),
            "the deployed split must derive the deployed surplus"
        );
    }

    /// Both SSA batch knobs are bounded by [`MAX_SSA_BATCH_SIZE`], and the `range` attribute on
    /// `max_ssas_per_request` has to spell that ceiling out as a literal — so assert the two agree.
    ///
    /// Zero is rejected on both sides for different reasons: an Exit asking for zero SSAs would never
    /// send an `SsaRequest` at all, and an Entry accepting zero would reject every request it ever
    /// receives. Either way PIX silently stops working.
    #[test]
    fn ssa_batch_knobs_are_bounded_by_the_shared_ceiling() {
        // The literal in the `range` attribute must track the constant it stands for.
        let at_ceiling = PixGlobalConfig {
            max_ssas_per_request: MAX_SSA_BATCH_SIZE,
            ..Default::default()
        };
        assert!(
            at_ceiling.validate().is_ok(),
            "MAX_SSA_BATCH_SIZE itself must be accepted — the range literal has drifted below it"
        );
        let past_ceiling = PixGlobalConfig {
            max_ssas_per_request: MAX_SSA_BATCH_SIZE + 1,
            ..Default::default()
        };
        assert!(
            past_ceiling.validate().is_err(),
            "above MAX_SSA_BATCH_SIZE must be rejected — the range literal has drifted above it"
        );

        assert!(
            PixGlobalConfig {
                max_ssas_per_request: 0,
                ..Default::default()
            }
            .validate()
            .is_err(),
            "an Entry accepting zero SSAs per request would reject every request"
        );

        // The Exit-side knob now lives on `SupervisorConfig`, so it is `validate_pix_supervision`
        // that has to reject an out-of-range batch — reached through `HoprProtocolConfig`'s schema
        // validator rather than the incoming-config one, because the pairing needs the sibling
        // `pix.reconstructor` field that only the parent can see.
        // The budget is raised with the batch size, because the two are coupled: a batch of `n`
        // holds `n` live reconstructor cycles, and `validate_incoming_session_pix_config` refuses a
        // configuration whose declared memory cannot hold the batch it asks for. Leaving the default
        // 2 GiB here would make every case below fail on memory rather than on the batch range this
        // test is about.
        //
        // The delivery time is lowered for the same reason: the batch-scaled window has to stay shorter
        // than the reconstructor's registration lifetime, and 20 s x the ceiling does not.
        let with_supervision = |supervision: SupervisorConfig| HoprProtocolConfig {
            incoming_session_pix_config: IncomingSessionPixConfig {
                max_live_cycle_bytes: u64::MAX,
                supervision,
                ..Default::default()
            },
            ..Default::default()
        };

        for ssas_per_request in [0, MAX_SSA_BATCH_SIZE + 1] {
            assert!(
                with_supervision(SupervisorConfig {
                    ssas_per_request,
                    max_ssa_delivery_time: Duration::from_secs(4),
                    ..Default::default()
                })
                .validate()
                .is_err(),
                "ssas_per_request of {ssas_per_request} is outside 1..={MAX_SSA_BATCH_SIZE} and must be rejected"
            );
        }

        assert!(
            with_supervision(SupervisorConfig {
                ssas_per_request: MAX_SSA_BATCH_SIZE,
                max_ssa_delivery_time: Duration::from_secs(4),
                ..Default::default()
            })
            .validate()
            .is_ok(),
            "the ceiling itself must be accepted"
        );

        // The scaled deadlines are what the supervisor actually arms, so the 24 h cap has to be
        // applied to the product. A per-cycle duration that is fine alone must be rejected once the
        // batch multiplies it past the cap.
        //
        // Derived from the ceiling rather than written out, so this keeps testing the multiplication
        // if `MAX_SSA_BATCH_SIZE` moves again: just over `cap / n` is legal on its own at any `n`,
        // and always over the cap once `n` of them are chained.
        const SUPERVISOR_DURATION_CAP: Duration = Duration::from_secs(24 * 3600);
        let per_cycle = SUPERVISOR_DURATION_CAP / MAX_SSA_BATCH_SIZE as u32 + Duration::from_secs(1);
        assert!(
            with_supervision(SupervisorConfig {
                ssas_per_request: MAX_SSA_BATCH_SIZE,
                max_deposit_wait: per_cycle,
                max_ssa_delivery_time: Duration::from_secs(4),
                ..Default::default()
            })
            .validate()
            .is_err(),
            "{MAX_SSA_BATCH_SIZE} x {per_cycle:?} of deposit wait exceeds the supervisor duration cap and must be \
             rejected"
        );
    }

    /// The supervisor must be validated against the reconstructor this node will actually build.
    ///
    /// The pairing check used to read `SsaReconstructorConfig::default()` from inside a validator
    /// that could see only `incoming_session_pix_config`. Once `pix.reconstructor` became
    /// operator-settable that made the check certify a pairing the node does not run: the two halves
    /// are siblings, and the one doing the checking could not see the other.
    ///
    /// `max_recovery_idle` must not exceed the reconstructor's `unused_verifier_lifetime` — a
    /// supervisor waiting past the point where reconstructor state is dropped is waiting on a cycle
    /// that can no longer complete. Shortening the *reconstructor* is therefore enough to invalidate
    /// a supervisor that was valid at the defaults, and that is exactly what a validator reading the
    /// default cannot notice.
    #[test]
    fn supervision_is_validated_against_the_configured_reconstructor_not_the_default() {
        let shortened = HoprProtocolConfig {
            pix: PixGlobalConfig {
                reconstructor: PixReconstructorConfig {
                    unused_verifier_lifetime: Duration::from_secs(30),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(
            shortened.pix.validate().is_ok(),
            "the shortened lifetime is valid on its own — the conflict is with its sibling"
        );
        assert!(
            validate_incoming_session_pix_config(&shortened.incoming_session_pix_config).is_ok(),
            "and the supervisor is valid on its own too, which is why neither field validator catches this"
        );
        assert!(
            shortened.validate().is_err(),
            "a 30 s verifier lifetime cannot support the default 60 s max_recovery_idle, and only the parent-level \
             check can see both"
        );

        assert!(
            HoprProtocolConfig::default().validate().is_ok(),
            "the shipping defaults must still pair"
        );
    }

    #[test]
    fn egress_backpressure_timeout_rejects_sub_minimum_values() {
        assert!(validate_egress_backpressure_timeout(&Duration::ZERO).is_err());
        assert!(validate_egress_backpressure_timeout(&Duration::from_micros(500)).is_err());
        assert!(validate_egress_backpressure_timeout(&MIN_EGRESS_BACKPRESSURE_TIMEOUT).is_ok());
        assert!(validate_egress_backpressure_timeout(&DEFAULT_EGRESS_BACKPRESSURE_TIMEOUT).is_ok());
    }

    #[test]
    fn stream_protocol_config_default_is_valid() {
        assert!(StreamProtocolConfig::default().validate().is_ok());
    }

    #[test]
    fn test_valid_domains_for_looks_like_a_domain() {
        assert!(looks_like_domain("localhost"));
        assert!(looks_like_domain("hoprnet.org"));
        assert!(looks_like_domain("hub.hoprnet.org"));
    }

    #[test]
    fn test_valid_domains_for_does_not_look_like_a_domain() {
        assert!(!looks_like_domain(".org"));
        assert!(!looks_like_domain("-hoprnet-.org"));
    }

    #[test]
    fn test_valid_domains_should_be_reachable() {
        assert!(!is_reachable_domain("google.com"));
    }

    #[test]
    fn test_verify_valid_ip4_addresses() {
        assert!(validate_ipv4_address("1.1.1.1").is_ok());
        assert!(validate_ipv4_address("1.255.1.1").is_ok());
        assert!(validate_ipv4_address("187.1.1.255").is_ok());
        assert!(validate_ipv4_address("127.0.0.1").is_ok());
    }

    #[test]
    fn test_verify_invalid_ip4_addresses() {
        assert!(validate_ipv4_address("1.256.1.1").is_err());
        assert!(validate_ipv4_address("-1.1.1.255").is_err());
        assert!(validate_ipv4_address("127.0.0.256").is_err());
        assert!(validate_ipv4_address("1").is_err());
        assert!(validate_ipv4_address("1.1").is_err());
        assert!(validate_ipv4_address("1.1.1").is_err());
        assert!(validate_ipv4_address("1.1.1.1.1").is_err());
    }

    #[test]
    fn test_verify_valid_dns_addresses() {
        assert!(validate_dns_address("localhost").is_ok());
        assert!(validate_dns_address("google.com").is_ok());
        assert!(validate_dns_address("hub.hoprnet.org").is_ok());
    }

    #[test]
    fn test_verify_invalid_dns_addresses() {
        assert!(validate_dns_address("-hoprnet-.org").is_err());
    }

    #[test]
    fn test_multiaddress_on_dappnode_default() {
        temp_env::with_var("DAPPNODE", Some("true"), || {
            assert_eq!(default_multiaddr_transport(1234), "tcp/1234");
        });
    }

    #[cfg(feature = "p2p-announce-quic")]
    #[test]
    fn test_multiaddress_on_non_dappnode_default() {
        temp_env::with_vars([("DAPPNODE", Some("false")), ("HOPRD_NAT", Some("false"))], || {
            assert_eq!(default_multiaddr_transport(1234), "udp/1234/quic-v1");
        });
    }

    #[cfg(not(feature = "p2p-announce-quic"))]
    #[test]
    fn test_multiaddress_on_non_dappnode_default() {
        assert_eq!(default_multiaddr_transport(1234), "tcp/1234");
    }

    #[test]
    fn test_multiaddress_on_non_dappnode_uses_nat() {
        temp_env::with_var("HOPRD_NAT", Some("true"), || {
            assert_eq!(default_multiaddr_transport(1234), "tcp/1234");
        });
    }

    #[cfg(feature = "p2p-announce-quic")]
    #[test]
    fn test_multiaddress_on_non_dappnode_not_uses_nat() {
        temp_env::with_var("HOPRD_NAT", Some("false"), || {
            assert_eq!(default_multiaddr_transport(1234), "udp/1234/quic-v1");
        });
    }

    #[cfg(not(feature = "p2p-announce-quic"))]
    #[test]
    fn test_multiaddress_on_non_dappnode_not_uses_nat() {
        temp_env::with_var("HOPRD_NAT", Some("false"), || {
            assert_eq!(default_multiaddr_transport(1234), "tcp/1234");
        });
    }

    #[cfg(feature = "p2p-announce-quic")]
    #[test]
    fn test_multiaddress_on_dappnode_not_uses_nat() {
        temp_env::with_vars([("DAPPNODE", Some("true")), ("HOPRD_NAT", Some("false"))], || {
            assert_eq!(default_multiaddr_transport(1234), "udp/1234/quic-v1");
        });
    }

    #[cfg(not(feature = "p2p-announce-quic"))]
    #[test]
    fn test_multiaddress_on_dappnode_not_uses_nat() {
        temp_env::with_vars([("DAPPNODE", Some("true")), ("HOPRD_NAT", Some("false"))], || {
            assert_eq!(default_multiaddr_transport(1234), "tcp/1234");
        });
    }

    // --- HostConfig::FromStr tests ---

    #[test]
    fn host_config_parses_ipv4_address() {
        let cfg = HostConfig::from_str("1.2.3.4:9091").unwrap();
        insta::assert_debug_snapshot!(cfg);
    }

    #[test]
    fn host_config_parses_domain() {
        let cfg = HostConfig::from_str("example.com:443").unwrap();
        insta::assert_debug_snapshot!(cfg);
    }

    #[test]
    fn host_config_rejects_missing_port() {
        assert!(HostConfig::from_str("1.2.3.4").is_err());
    }

    #[test]
    fn host_config_rejects_invalid_port() {
        assert!(HostConfig::from_str("1.2.3.4:abc").is_err());
    }

    #[test]
    fn host_config_rejects_invalid_host() {
        assert!(HostConfig::from_str("-invalid-.com:80").is_err());
    }

    #[test]
    fn host_config_display_roundtrip() {
        let cfg = HostConfig {
            address: HostType::IPv4("10.0.0.1".into()),
            port: 8080,
        };
        insta::assert_yaml_snapshot!(cfg.to_string());
    }

    // --- TryFrom<&HostConfig> for Multiaddr tests ---

    #[test]
    fn multiaddr_from_ipv4_host_config() {
        let cfg = HostConfig {
            address: HostType::IPv4("1.2.3.4".into()),
            port: 9091,
        };
        let addr = Multiaddr::try_from(&cfg).unwrap();
        insta::assert_yaml_snapshot!(addr.to_string());
    }

    #[test]
    fn multiaddr_from_domain_host_config() {
        let cfg = HostConfig {
            address: HostType::Domain("example.com".into()),
            port: 443,
        };
        let addr = Multiaddr::try_from(&cfg).unwrap();
        insta::assert_yaml_snapshot!(addr.to_string());
    }

    // --- SessionGlobalConfig validation tests ---

    #[test]
    fn session_global_config_default_is_valid() {
        let cfg = SessionGlobalConfig::default();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn session_global_config_too_low_idle_timeout_is_rejected() {
        let cfg = SessionGlobalConfig {
            idle_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn session_global_config_too_many_retries_is_rejected() {
        let cfg = SessionGlobalConfig {
            establish_max_retries: 21,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    // --- surb_degraded_notify_period tests ---

    #[test]
    fn surb_degraded_notify_period_defaults_to_one_second() {
        let cfg = SessionGlobalConfig::default();
        assert_eq!(
            Some(Duration::from_secs(1)),
            cfg.surb_degraded_notify_period,
            "the fast cadence must be on by default, or a dark forward path keeps the 15 s wait"
        );
        // And it is faster than the normal period it degrades from, which is what makes it useful.
        assert!(
            cfg.surb_degraded_notify_period < cfg.surb_balance_notify_period,
            "the degraded period must report faster than the normal one"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn surb_degraded_notify_period_null_disables_it() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("surb_degraded_notify_period: null").context("null must parse")?;
        assert_eq!(None, cfg.surb_degraded_notify_period);
        assert!(cfg.validate().is_ok(), "disabling the degraded period is valid");
        Ok(())
    }

    #[test]
    fn surb_degraded_notify_period_below_the_floor_is_rejected() {
        let cfg = SessionGlobalConfig {
            surb_degraded_notify_period: Some(Duration::from_millis(999)),
            ..Default::default()
        };
        assert!(
            cfg.validate().is_err(),
            "the same 1 s floor as the normal period applies"
        );

        let at_floor = SessionGlobalConfig {
            surb_degraded_notify_period: Some(Duration::from_secs(1)),
            ..Default::default()
        };
        assert!(at_floor.validate().is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn surb_degraded_notify_period_parses_humantime() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("surb_degraded_notify_period: 2s").context("a humantime period must parse")?;
        assert_eq!(Some(Duration::from_secs(2)), cfg.surb_degraded_notify_period);
        Ok(())
    }

    // --- surb_idle_notify_period tests ---

    #[test]
    fn surb_idle_notify_period_defaults_to_45_seconds() {
        let cfg = SessionGlobalConfig::default();
        assert_eq!(Some(Duration::from_secs(45)), cfg.surb_idle_notify_period);
        assert!(
            cfg.surb_idle_notify_period <= Some(cfg.idle_timeout / 4),
            "the default must not trigger the clamp warning"
        );
        assert!(
            cfg.surb_idle_notify_period > cfg.surb_balance_notify_period,
            "the idle period must report slower than the normal one, or it backs nothing off"
        );
        assert!(cfg.validate().is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn surb_idle_notify_period_null_disables_it() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("surb_idle_notify_period: null").context("null must parse")?;
        assert_eq!(None, cfg.surb_idle_notify_period);
        assert!(cfg.validate().is_ok(), "disabling the idle backoff is valid");
        Ok(())
    }

    #[test]
    fn surb_idle_notify_period_below_the_floor_is_rejected() {
        let cfg = SessionGlobalConfig {
            surb_idle_notify_period: Some(Duration::from_millis(999)),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        let at_floor = SessionGlobalConfig {
            surb_idle_notify_period: Some(Duration::from_secs(1)),
            ..Default::default()
        };
        assert!(at_floor.validate().is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn surb_idle_notify_period_parses_humantime() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("surb_idle_notify_period: 45s").context("a humantime period must parse")?;
        assert_eq!(Some(Duration::from_secs(45)), cfg.surb_idle_notify_period);
        Ok(())
    }

    // --- refusal_reply_budget tests ---

    #[test]
    fn refusal_reply_budget_defaults_to_a_burst_of_32_and_one_reply_a_second() {
        let cfg = SessionGlobalConfig::default();
        assert_eq!(
            Some(RefusalReplyBudget {
                burst: 32,
                refill_period: Duration::from_secs(1),
            }),
            cfg.refusal_reply_budget
        );
        assert!(cfg.validate().is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn refusal_reply_budget_defaults_when_omitted_from_the_config_file() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig = serde_saphyr::from_str("idle_timeout: 3m").context("must parse")?;
        assert_eq!(
            SessionGlobalConfig::default().refusal_reply_budget,
            cfg.refusal_reply_budget
        );
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn refusal_reply_budget_null_means_unlimited() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("refusal_reply_budget: null").context("null must parse")?;
        assert_eq!(None, cfg.refusal_reply_budget);
        assert!(cfg.validate().is_ok(), "an unbounded budget is valid");
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn refusal_reply_budget_parses_humantime() -> anyhow::Result<()> {
        let cfg: SessionGlobalConfig =
            serde_saphyr::from_str("refusal_reply_budget: { burst: 5, refill_period: 250ms }")
                .context("a humantime refill period must parse")?;
        assert_eq!(
            Some(RefusalReplyBudget {
                burst: 5,
                refill_period: Duration::from_millis(250),
            }),
            cfg.refusal_reply_budget
        );
        Ok(())
    }

    #[test]
    fn refusal_reply_budget_with_a_zero_refill_period_is_rejected() {
        let cfg = SessionGlobalConfig {
            refusal_reply_budget: Some(RefusalReplyBudget {
                burst: 1,
                refill_period: Duration::ZERO,
            }),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        let at_floor = SessionGlobalConfig {
            refusal_reply_budget: Some(RefusalReplyBudget {
                burst: 0,
                refill_period: MIN_REFUSAL_REPLY_REFILL_PERIOD,
            }),
            ..Default::default()
        };
        assert!(
            at_floor.validate().is_ok(),
            "a zero burst is a valid way to never answer"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn refusal_reply_budget_rejects_unknown_fields() {
        assert!(serde_saphyr::from_str::<SessionGlobalConfig>("refusal_reply_budget: { burts: 5 }").is_err());
    }

    #[test]
    fn stream_protocol_config_default_has_expected_values() {
        let cfg = StreamProtocolConfig::default();
        assert_eq!(cfg.per_peer_channel_capacity, DEFAULT_PER_PEER_CHANNEL_CAPACITY);
        assert_eq!(cfg.stream_open_timeout, DEFAULT_STREAM_OPEN_TIMEOUT);
        assert_eq!(
            cfg.frame_writer_backpressure_bytes,
            DEFAULT_FRAME_WRITER_BACKPRESSURE_BYTES
        );
        assert_eq!(cfg.egress_coalesce_delay, DEFAULT_EGRESS_COALESCE_DELAY);
        assert_eq!(cfg.egress_coalesce_max_packets, DEFAULT_EGRESS_COALESCE_MAX_PACKETS);
        assert_eq!(
            cfg.egress_coalesce_target_bytes(1000),
            DEFAULT_EGRESS_COALESCE_MAX_PACKETS * 1000
        );
        assert_eq!(
            StreamProtocolConfig {
                frame_writer_backpressure_bytes: 500,
                ..cfg
            }
            .egress_coalesce_target_bytes(1000),
            500
        );
        cfg.validate().expect("default StreamProtocolConfig must be valid");
    }

    #[test]
    fn stream_protocol_config_zero_capacity_is_rejected() {
        let cfg = StreamProtocolConfig {
            per_peer_channel_capacity: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn stream_protocol_config_zero_backpressure_bytes_is_rejected() {
        let cfg = StreamProtocolConfig {
            frame_writer_backpressure_bytes: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn stream_protocol_config_zero_stream_open_timeout_is_rejected() {
        let cfg = StreamProtocolConfig {
            stream_open_timeout: Duration::ZERO,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn stream_protocol_config_zero_backpressure_timeout_is_rejected() {
        // Proves the field `#[validate(custom)]` attribute is actually wired into the derived
        // `StreamProtocolConfig::validate()` — which the parent `HoprProtocolConfig`/`HoprLibConfig`
        // invoke via `#[validate(nested)]` at node build time (builder.rs `cfg.validate()?`).
        let cfg = StreamProtocolConfig {
            egress_backpressure_timeout: Duration::ZERO,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn stream_protocol_config_coalesce_bounds_are_enforced() {
        assert!(
            StreamProtocolConfig {
                egress_coalesce_delay: Duration::ZERO,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            StreamProtocolConfig {
                egress_coalesce_delay: MAX_EGRESS_COALESCE_DELAY,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            StreamProtocolConfig {
                egress_coalesce_delay: MAX_EGRESS_COALESCE_DELAY + Duration::from_millis(1),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            StreamProtocolConfig {
                egress_coalesce_max_packets: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            StreamProtocolConfig {
                egress_coalesce_max_packets: 1,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn stream_protocol_config_coalesce_fields_parse_from_yaml() -> anyhow::Result<()> {
        let configured: StreamProtocolConfig =
            serde_saphyr::from_str("egress_coalesce_delay: 12ms\negress_coalesce_max_packets: 8\n")
                .context("configured coalesce fields must parse")?;
        assert_eq!(Duration::from_millis(12), configured.egress_coalesce_delay);
        assert_eq!(8, configured.egress_coalesce_max_packets);
        configured
            .validate()
            .context("configured coalesce fields must validate")?;

        let disabled: StreamProtocolConfig =
            serde_saphyr::from_str("egress_coalesce_delay: 0s\n").context("zero coalesce delay must parse")?;
        assert_eq!(Duration::ZERO, disabled.egress_coalesce_delay);
        assert_eq!(
            DEFAULT_EGRESS_COALESCE_MAX_PACKETS,
            disabled.egress_coalesce_max_packets
        );
        disabled.validate().context("disabled coalescing must validate")?;

        let omitted: StreamProtocolConfig = serde_saphyr::from_str("per_peer_channel_capacity: 1024\n")
            .context("omitted coalesce fields must parse")?;
        assert_eq!(DEFAULT_EGRESS_COALESCE_DELAY, omitted.egress_coalesce_delay);
        assert_eq!(DEFAULT_EGRESS_COALESCE_MAX_PACKETS, omitted.egress_coalesce_max_packets);
        omitted
            .validate()
            .context("config with omitted coalesce fields must validate")?;

        Ok(())
    }
}
