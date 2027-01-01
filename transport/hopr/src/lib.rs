//! The crate aggregates and composes individual transport level objects and functionality
//! into a unified [`crate::HoprTransport`] object with the goal of isolating the transport layer
//! and defining a fully specified transport API.
//!
//! See also the `hopr_protocol_start` crate for details on Start sub-protocol which initiates a Session.
//!
//! As such, the transport layer components should be only those that are directly necessary to:
//!
//! 1. send and receive a packet, acknowledgement or ticket aggregation request
//! 2. send and receive a network telemetry request
//! 3. automate transport level processes
//! 4. algorithms associated with the transport layer operational management
//! 5. interface specifications to allow modular behavioral extensions

/// Configuration of the [crate::HoprTransport].
pub mod config;
/// Constants used and exposed by the crate.
pub mod constants;
/// Errors used by the crate.
pub mod errors;
pub mod observer;
/// Priority scheduling of the outgoing traffic classes (session data, probes, noise).
pub mod output_priority;
/// Graph-based path planning for the HOPR transport layer.
pub mod path;
/// Transport binary protocol layer (codec, pipeline, heartbeat, stream).
pub mod protocol;
/// Test utilities: emulated peer wiring, stub chain API, shared keypair/payload fixtures.
/// Enabled by the `testing` feature; every item is a zero-cost no-op stub when absent.
#[cfg(feature = "testing")]
pub mod testing;

mod multiaddrs;
/// Context propagation for locally originated packets.
pub mod trace_context;

/// Outgoing application sender retaining the originating tracing context.
pub type HoprMessageSender = trace_context::ContextSender<(DestinationRouting, ApplicationDataOut)>;

#[cfg(feature = "capture")]
mod capture;
mod pipeline;
pub mod socket;

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use constants::MAXIMUM_MSG_OUTGOING_BUFFER_SIZE;
use futures::{FutureExt, SinkExt, StreamExt, channel::mpsc::Sender};
use futures_concurrency::stream::StreamExt as ConcurrentStreamExt;
pub use hopr_api::{
    Multiaddr, PeerId,
    network::{Health, traits::NetworkView},
    types::{
        crypto::{
            keypairs::{ChainKeypair, Keypair, OffchainKeypair},
            types::{HalfKeyChallenge, Hash, OffchainPublicKey, SimplePseudonym},
        },
        internal::{prelude::HoprPseudonym, routing::RoutingOptions},
    },
};
use hopr_api::{
    chain::{ChainKeyOperations, ChainReadAccountOperations, ChainReadChannelOperations, ChainValues},
    ct::{CoverTrafficGeneration, ProbingTrafficGeneration},
    graph::{NetworkGraphUpdate, NetworkGraphView, traits::EdgeObservableRead},
    network::{BoxedProcessFn, NetworkStreamControl},
    types::primitive::prelude::*,
};
pub use hopr_crypto_packet::HoprPixSpec;
pub use hopr_protocol_app::prelude::{ApplicationData, ApplicationDataIn, ApplicationDataOut, Tag};
pub use hopr_protocol_hopr::{MIN_TRACKED_PACKETS, MemorySurbStore, SurbStore, UnackedValueLedger, peer_id_mapper};
/// Re-exported so a consumer can name `<HoprPixSpec as PixSpec>::DepositAddress` and assert at
/// compile time that it is the variant it can actually settle. Which instantiation is in play is
/// a feature-graph outcome rather than a local decision, and getting it wrong is otherwise silent
/// until deposits stop happening at runtime.
pub use hopr_protocol_pix::PixSpec;
pub use hopr_protocol_pix::RecoveredSsa;
use hopr_protocol_pix::ShareResolution;
/// Packet mixing API, re-exported whole so a consumer of the transport object can configure and
/// inspect the mixer without pinning `hopr-transport-mixer` itself.
///
/// Every engine feature is already enabled by this crate's dependency declaration, so `create`,
/// `poisson_channel`, `channel` and `MixerSink` are reached through this module.
pub use hopr_transport_mixer as mixer;
pub use hopr_transport_probe::{
    Dial, NeighborTelemetry, PathTelemetry, ProbeControl,
    errors::ProbeError,
    ping::{ManualProbeRequest, PingQueryReplier},
};
use hopr_transport_probe::{
    Probe,
    ping::{PingConfig, Pinger},
};
pub use hopr_transport_session as session;
use hopr_transport_session::{
    AdmissionToken, AgreedSsaQuota, DispatchResult, HoprSessionInPixEvent, HoprSessionOutPixEvent, PixToolbox,
    SessionManager, SessionManagerConfig, SurbAdmissionControl,
};
pub use hopr_transport_session::{
    Capabilities as SessionCapabilities, Capability as SessionCapability, FlowControlConfig, HoprSession,
    IncomingSession, InvalidPixParams, LOCAL_PIX_SUITE, PixParams, SESSION_MTU, SURB_SIZE, ServiceId,
    SessionAdmissionReply, SessionAdmissionSink, SessionClientConfig, SessionId, SessionTarget, StartErrorReason,
    SurbBalancerConfig,
    errors::{SessionManagerError, TransportSessionError},
};
#[cfg(feature = "telemetry")]
pub use hopr_transport_session::{SessionAckMode, SessionLifecycleState};
#[cfg(feature = "runtime-tokio")]
pub use hopr_transport_session::{transfer_session, transfer_session_datagram};
pub use hopr_transport_tag_allocator::TagAllocatorConfig;
use hopr_utils::{
    network_types::{
        crossfire_sink::{CrossfireSink, bounded_sink_channel},
        prelude::*,
    },
    runtime::AbortableList,
};
pub use multiaddr::Protocol;
use tracing::{Instrument, debug, warn};

#[cfg(feature = "runtime-tokio")]
use crate::path::BackgroundPathCacheRefreshable;
pub use crate::{
    config::HoprProtocolConfig,
    observer::{TransportEvent, TransportObserver},
    protocol::PeerProtocolCounterRegistry,
};
use crate::{
    config::PixGlobalConfig,
    constants::{SESSION_INITIATION_MAX_RESENDS, SESSION_INITIATION_RESEND_INTERVAL, SESSION_INITIATION_TIMEOUT_BASE},
    errors::HoprTransportError,
    multiaddrs::strip_p2p_protocol,
    path::{HoprGraphPathSelector, PathPlanner},
    pipeline::HoprPacketPipelineBuilder,
    socket::HoprSocket,
};

pub const APPLICATION_TAG_RANGE: std::ops::Range<Tag> = Tag::APPLICATION_TAG_RANGE;

pub use hopr_api as api;
use hopr_api::{
    chain::{ChainReadTicketOperations, ChainWriteTicketOperations, PixDepositSecret},
    node::{PixAddressId, PixDepositAddressReceived, PixEvent, PixNewDepositAddress, PixPrivateKeyRecovered},
    tickets::TicketFactory,
    types::{
        internal::{NodeId, routing::DestinationRouting},
        primitive::bounded::BoundedVec,
    },
};
use hopr_crypto_packet::HoprShareResolution;
use hopr_network_graph::FocusedLoopback;
use rust_stream_ext_concurrent::then_concurrent::StreamThenConcurrentExt;

lazy_static::lazy_static! {
    static ref RANDOM_DATA: [u8; 400] = hopr_api::types::crypto_random::random_bytes();
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_SURB_GENERATION_BUMPS: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_surb_generation_bumps_total",
            "SURB generation bumps after a dead relayer verdict",
        )
        .unwrap();
    static ref METRIC_SURB_PENDING_LOST: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_surb_pending_lost_total",
            "SURB records the capacity-bounded pending map could not hold and evicted before their replies came home: an evicted record settles no race and is never written off. A non-zero rate means the map is undersized for the node's outstanding SURBs; raise surb_store.pending_surb_max_bytes",
        )
        .unwrap();
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_ACK_SILENCE_VERDICTS: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_ack_silence_verdicts_total",
            "Silence verdicts: next hops judged silent, that is unacknowledging despite traffic while others acknowledge; a peer judged silent again counts again (they are only observed, not acted on)",
        )
        .unwrap();
    static ref METRIC_ACK_SILENT_PEERS: hopr_api::types::telemetry::SimpleGauge =
        hopr_api::types::telemetry::SimpleGauge::new(
            "hopr_ack_silence_silent_peers",
            "Next hops currently judged silent (they are only observed, not acted on)",
        )
        .unwrap();
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    // Observability only, by design: several peers staying degraded at once makes this trigger
    // inject confirming loopbacks indefinitely at the shared rate-limit floor, with no existing
    // cap on the total sustained rate (see MIN_INJECTION_INTERVAL and MAX_ANOMALOUS_PEERS_PER_TICK
    // below). A sustained rate pinned near 1 / MIN_INJECTION_INTERVAL is the signature to alert on;
    // this counter does not itself cap or damp that rate.
    static ref METRIC_SURB_RECOVERY_LOOPBACKS: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_surb_recovery_loopbacks_total",
            "Confirming loopbacks injected by the SURB-collapse recovery trigger, across both its sources. A rate sustained near the trigger's own rate-limit floor for a long time means several peers are staying degraded at once",
        )
        .unwrap();
}

/// Fraction of the SURB ring buffer a Session's balancer target may occupy.
///
/// The remainder is headroom for balancer overshoot. The target used to be the ring buffer capacity
/// itself, which left none: a Session whose buffer sat at target — the normal state when Entry → Exit
/// traffic far exceeds the reverse, since the Exit then drains almost nothing — turned every
/// overshot SURB into an immediate eviction of the oldest entry. Under PIX that is a lost SSA share,
/// not just a lost SURB, because a share reaches the reconstructor only when its SURB is used.
const SURB_BUFFER_TARGET_NUMERATOR: usize = 2;
const SURB_BUFFER_TARGET_DENOMINATOR: usize = 3;

/// Largest SURB buffer target a Session may request, given the ring buffer capacity backing it.
///
/// Kept strictly below `rb_capacity` so the balancer has somewhere to overshoot into before the
/// ring buffer starts overwriting. See [`SURB_BUFFER_TARGET_NUMERATOR`].
const fn surb_buffer_target_ceiling(rb_capacity: usize) -> usize {
    // Saturating rather than wrapping: an operator-supplied capacity is only range-validated at the
    // low end, and the multiplication would otherwise overflow on an absurd value.
    rb_capacity.saturating_mul(SURB_BUFFER_TARGET_NUMERATOR) / SURB_BUFFER_TARGET_DENOMINATOR
}

/// Bridges the [`SessionManager`]'s admission seam onto the packet pipeline's SURB store.
///
/// This is the only crate that sees both sides — the session crate cannot name
/// `hopr-protocol-hopr`, and the store cannot name the session crate — so the adapter has to live
/// here, which is also why it is constructed in [`HoprTransport::new`] rather than inside either
/// component. It is pure delegation: the manager already knows when a Session becomes established
/// and when it is torn down, and the store already owns the sizing and the idempotency, so the
/// adapter adds no policy of its own.
struct StoreSurbAdmission {
    store: MemorySurbStore,
    /// Its pending SURBs are written off when a new generation wipes the counterparty's stock.
    round_trips: protocol::surb_telemetry::SurbRoundTripRegistry,
}

/// Forwards the share-less SURBs the `store` takes in to `note` on `target`, which it holds only weakly: the
/// manager already owns the store through [`StoreSurbAdmission`], so a strong reference would be a cycle.
fn forward_shareless_surbs<T: Send + Sync + 'static>(
    store: &MemorySurbStore,
    target: &Arc<T>,
    note: impl Fn(&T, &HoprPseudonym, u64) + Send + Sync + 'static,
) -> bool {
    let target = Arc::downgrade(target);
    store.set_shareless_observer(Arc::new(move |pseudonym, count| {
        if let Some(target) = target.upgrade() {
            note(&target, pseudonym, count);
        }
    }))
}

impl SurbAdmissionControl for StoreSurbAdmission {
    fn admit(&self, pseudonym: &SessionId, expected_surbs: usize) -> AdmissionToken {
        AdmissionToken::from_raw(self.store.admit(pseudonym, expected_surbs))
    }

    fn retire(&self, pseudonym: &SessionId, token: AdmissionToken) {
        self.store.retire(pseudonym, token.into_raw());
    }

    fn raise_target(&self, pseudonym: &SessionId, token: AdmissionToken, expected_surbs: usize) {
        self.store
            .raise_admitted_capacity(pseudonym, token.into_raw(), expected_surbs);
    }

    fn advance_generation(&self, pseudonym: &SessionId) {
        // Taken first: only SURBs minted before it are stale, the repeat's own are not.
        let cutoff = std::time::Instant::now();
        self.store.bump_generation(pseudonym);
        // The registry walk is too long for a runtime worker.
        let (registry, pseudonym) = (self.round_trips.clone(), *pseudonym);
        hopr_utils::runtime::prelude::spawn(async move {
            if let Err(error) = hopr_utils::parallelize::cpu::spawn_blocking(
                move || registry.write_off_pending(&pseudonym, cutoff),
                "surb_write_off_pending",
            )
            .await
            {
                tracing::warn!(%error, "pending SURBs were not written off after a new SURB generation");
            }
        });
    }
}

/// Share of the counter flush interval a conformance report waits for its packets' acknowledgments.
///
/// See [`PeerProtocolCounterRegistry::drain_settled`] for why it waits at all. A third of the
/// interval is 5 s at the 15 s default: it outlasts the multi-second acknowledgment lag of a cold
/// burst measured in hoprnet#8484, and leaves every report a full interval's worth of sends.
const COUNTER_FLUSH_ACK_GRACE_DIVISOR: u32 = 3;

/// How long each protocol-conformance report waits for acknowledgments of the packets it counts.
fn counter_flush_ack_grace(flush_interval: Duration) -> Duration {
    flush_interval / COUNTER_FLUSH_ACK_GRACE_DIVISOR
}

/// The environment variable that overrides `session.surb_degraded_notify_period`, in milliseconds.
const SURB_DEGRADED_NOTIFY_PERIOD_ENV: &str = "HOPR_SESSION_SURB_DEGRADED_NOTIFY_PERIOD_MS";

/// The Exit's degraded SURB notification period: `raw` (the environment override) when it parses as
/// milliseconds, the configured one otherwise.
///
/// The floor is `MIN_SURB_BUFFER_NOTIFICATION_PERIOD`, enforced once in `SessionManager::new`. A period at or
/// above the normal one reports no faster, and `spawn_exit_keep_alive` treats it as disabled rather than
/// switching between two equal cadences.
fn surb_degraded_notify_period_override(raw: Option<&str>, configured: Option<Duration>) -> Option<Duration> {
    raw.and_then(|s| s.parse::<u64>().ok())
        .map(|ms| Some(Duration::from_millis(ms)))
        .unwrap_or(configured)
}

/// Looks up the packet key of the given [`PeerId`] with the [`peer_id_mapper`].
pub fn peer_id_to_public_key(peer_id: &PeerId) -> crate::errors::Result<OffchainPublicKey> {
    peer_id_mapper().map_id_to_public(peer_id).ok_or_else(|| {
        crate::errors::HoprTransportError::Other(anyhow::anyhow!("no offchain public key for peer_id {peer_id}"))
    })
}

/// `focused_loopback` ranks a loop `Forward` when some relay in it has a graph edge into one
/// of the requested exits that is not already earlier in the same loop; everything else that
/// still closes back to `me` over a return edge ranks `Return` -- and `Forward` candidates are
/// sorted ahead of `Return` ones. With a single exit `opk`, this means: a loop where `opk` is
/// the *first* relay can never be `Forward` (`opk` is already "earlier in the loop" at every
/// position, including its own), so it is always `Return`; a loop where `opk` appears later is
/// always `Forward` (the relay immediately before it necessarily has an edge into `opk` --
/// that is the edge the search just walked). A `Forward` candidate need not even contain `opk`
/// as a relay in the usual sense; `path.contains` cannot tell these apart. What matters here is
/// whether `opk`'s own egress edge from `me` -- the one that just stalled -- is the edge this
/// loop actually sends over, which is true only when `opk` is the first relay
/// (`path.first() == Some(&opk)`).
///
/// A pure Forward-before-Return sort followed by truncation would let a crossing (`opk`-first)
/// candidate -- always `Return` for a single exit -- be silenced by 8 or more unrelated `Forward`
/// candidates ranked ahead of it, no matter how many exist. `hopr-network-graph` 0.18.0
/// (hopr-impls#176) closes exactly this gap in `focused_loopback` itself: it partitions candidates
/// into "crosses as first hop" and the rest, sorts each group Forward-before-Return independently,
/// then fairly interleaves the two before truncating, so each group keeps at least `min(its own
/// count, take_count / 2)` -- truncation can no longer let either side's sheer count crowd the
/// other out. 8 is kept as-is: the one real-graph reproduction that motivated the discriminator fix
/// above found only 2 total candidates, well within this floor either way.
const LOOPBACK_CANDIDATES: usize = 8;

/// Minimum spacing between loopback injections from either recovery trigger, across all peers. A
/// single congestion episode (or a SURB-collapse recheck tick) plausibly flags several peers
/// together, which would otherwise recover in a burst and fire that many unpaced probes back into
/// a node still climbing out of its own overload. One probe every half second is frequent enough
/// to still beat the background prober's own schedule by a wide margin while bounding the burst.
///
/// This serializes recovery confirmations: N peers recovering together take roughly
/// `N * MIN_INJECTION_INTERVAL` to all get probed, since each one waits out the shared window
/// before its injection fires. At 40 simultaneously-recovering peers that is about 20 s --
/// comparable to, and potentially slower than, the ~19 s starvation window this trigger exists
/// to beat. The window is not scaled by burst size; a future revision may need to.
const MIN_INJECTION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// The maximum number of peers drawn from a single `surb_anomalous_peers` recheck tick.
///
/// The snapshot scans every edge in the graph, and most peers it flags are exactly the ones
/// `focused_loopback`'s own connected/funded-edge requirements then reject -- so a tick with many
/// flagged peers could otherwise run that many synchronous searches back-to-back before this task
/// next yields. Capping the batch bounds that work; a peer left over this tick is still anomalous
/// and is reconsidered on the next one, since this is a live recheck, not a queue.
///
/// `watch_recovery_triggers` rotates which window of the snapshot this cap selects by a batch's
/// worth on every tick, so "left over this tick, reconsidered next tick" holds regardless of
/// `surb_anomalous_peers`'s own iteration order -- including an implementation that returns the
/// exact same order every call, which a cap with no rotation of its own would starve past the
/// first `MAX_ANOMALOUS_PEERS_PER_TICK` indefinitely.
const MAX_ANOMALOUS_PEERS_PER_TICK: usize = 16;

/// Watches two sources of peers worth a forced confirming loopback and triggers one through each,
/// through a single shared rate limiter:
///
/// 1. [`protocol::stream::process_stream_protocol`]'s `recovered_peers`, fired once a peer's egress congestion clears
///    -- the channel graph's starvation verdict on it can then clear from a genuine confirmation instead of waiting for
///    the next scheduled background probe.
/// 2. A recurring recheck of [`FocusedLoopback::surb_anomalous_peers`], fired on every tick of `surb_anomaly_ticks`.
///    This covers the case the first source does not: a peer whose SURB round-trip delivery rate collapsed on its own,
///    without this node ever stalling its own egress write pump, so no congestion-clear event for it exists at all.
///
/// Both sources feed one stream so `last_injected` below is genuinely shared state -- a burst from
/// either or both sources is paced by the same clock, with no cross-task synchronization needed.
///
/// Fire-and-forget by design, matching [`Pinger::loopback`]: a peer this node has no loopback path
/// to yet (e.g. too few funded channels nearby) is silently skipped, not retried — the next
/// recovery event or recheck tick for the same peer (or the background prober, eventually) gets
/// another chance. The rate limit, in contrast, defers rather than drops: every peer that already
/// resolved a genuine, path-validated confirmation waits out the remaining window and still gets
/// probed, so a burst of peers reported together is paced, not thinned out.
///
/// A peer legitimately keeps reappearing in `surb_anomalous_peers` across several ticks after its
/// confirming loopback lands -- its delivery rate does not jump back above the healthy floor
/// instantly. That is expected, not a bug to chase: the shared rate limiter is what keeps repeated
/// reports from flooding it with probes, not a need to track "already confirmed" state here.
///
/// The same peer can be reported by both sources in close succession (its egress congestion
/// clears right as a stale `surb_anomalous_peers` snapshot still names it) and fire two loopbacks
/// for it. This is accepted as harmless duplicate work, not deduped: the second loopback just
/// reconfirms an already-confirmed edge, paced the same as any other peer by the shared rate
/// limiter. A dedupe window would need its own clock to define "close succession" across these two
/// sources -- the egress-recovery channel is purely event-driven with no tick boundary of its own,
/// so "already requested this tick" has no natural meaning for it -- which is new state and
/// complexity for a purely cosmetic efficiency gain.
async fn watch_recovery_triggers<Graph, Ticks>(
    me: OffchainPublicKey,
    graph: Graph,
    ping: Pinger,
    recovered_peers: crossfire::AsyncRx<crossfire::mpsc::Array<PeerId>>,
    surb_anomaly_ticks: Ticks,
) where
    Graph: FocusedLoopback,
    Ticks: futures::Stream<Item = ()> + Unpin,
{
    use futures::StreamExt as _;
    let recovered_peers = recovered_peers.into_stream();

    let mut last_injected: Option<std::time::Instant> = None;

    // `futures::future::ready` rather than an `async move` block: `peer_id_to_public_key` is
    // synchronous, and a `FilterMap` over an async block is never `Unpin` (the block is a
    // self-referential generator), which `Merge::next()` below requires.
    let recovered = recovered_peers.filter_map(|peer_id| {
        futures::future::ready(match peer_id_to_public_key(&peer_id) {
            Ok(opk) => Some(opk),
            Err(error) => {
                tracing::debug!(%peer_id, %error, "failed to resolve recovered peer's offchain public key");
                None
            }
        })
    });
    // Advances by a batch's worth on every tick, wrapping around the *current* snapshot's length --
    // not carried over between snapshots, which can differ in size as peers become or stop being
    // anomalous. This makes the per-tick cap's fairness independent of `surb_anomalous_peers`'s own
    // iteration order: even an implementation that returns the exact same order every call still has
    // every peer fall inside the window within `ceil(len / MAX_ANOMALOUS_PEERS_PER_TICK)` ticks,
    // instead of a stable ordering starving everything past the first batch indefinitely.
    let mut anomaly_cursor = 0usize;
    let anomalous = surb_anomaly_ticks.flat_map(|()| {
        let peers = graph.surb_anomalous_peers();
        let len = peers.len();
        let window: Vec<_> = if len <= MAX_ANOMALOUS_PEERS_PER_TICK {
            peers
        } else {
            let start = anomaly_cursor % len;
            anomaly_cursor = anomaly_cursor.wrapping_add(MAX_ANOMALOUS_PEERS_PER_TICK);
            peers
                .into_iter()
                .cycle()
                .skip(start)
                .take(MAX_ANOMALOUS_PEERS_PER_TICK)
                .collect()
        };
        futures::stream::iter(window)
    });

    let mut triggered = recovered.merge(anomalous);
    while let Some(opk) = triggered.next().await {
        confirm_recovered_peer(me, &graph, &ping, opk, &mut last_injected).await;
    }

    tracing::debug!(
        task = %HoprTransportProcess::SurbRecoveryProbe,
        "long-running background task finished"
    );
}

/// Finds a loopback path through `peer`, strips `me` from both ends, waits out the shared
/// rate-limit window if one is already running, and fires the confirming probe.
///
/// Extracted so [`watch_recovery_triggers`]'s two trigger sources share one call site and,
/// through `last_injected`, one rate limiter -- not two independently paced ones.
///
/// A successful reply to this loopback clears the graph's starvation verdict on `peer`
/// immediately, even while this node's own egress congestion (the condition the first trigger
/// source watches for) is still ongoing. This is intentional, not an oversight: a successful
/// loopback through `peer` proves that relay itself is forwarding and replying correctly right
/// now, which is true regardless of whatever this node's own write pump is doing concurrently --
/// the two are different failure domains, and conflating them by waiting for this node's own
/// congestion to clear first would only delay a confirmation that is already available.
async fn confirm_recovered_peer<Graph>(
    me: OffchainPublicKey,
    graph: &Graph,
    ping: &Pinger,
    peer: OffchainPublicKey,
    last_injected: &mut Option<std::time::Instant>,
) where
    Graph: FocusedLoopback,
{
    let exits = std::iter::once(peer).collect::<std::collections::HashSet<_>>();
    // Exactly `MIN_LOOPBACK_HOPS`: the shortest loop that still proves `peer` forwards, so
    // confirmation does not wait on a longer path than necessary.
    let candidates = graph.focused_loopback(hopr_network_graph::MIN_LOOPBACK_HOPS, Some(LOOPBACK_CANDIDATES), &exits);
    let Some((path, path_id, _relevance)) = candidates.into_iter().find(|(path, ..)| path.first() == Some(&peer))
    else {
        tracing::debug!(%peer, "no loopback path traversing the recovered peer is available yet");
        return;
    };

    // `focused_loopback` returns the relays with `me` appended as the closing hop.
    // `TaggedDestinationRouting::loopback` appends `me` again as the destination, so the raw
    // path would otherwise contain `me` twice -- which path validation rejects on every
    // single confirmation probe. Strip it first, the same way the other consumer of
    // `focused_loopback` (hopr-ct-full-network's `strip_loopback_endpoints`) already has to.
    // The leading-`me` strip below is defensive only: the current `focused_loopback`
    // invariants never produce a path with `me` leading (confirmed by mutation testing --
    // removing this branch still passes every existing test), but it's cheap insurance
    // against a future change to how that path is constructed.
    let mut path = path;
    if path.last() == Some(&me) {
        path.pop();
    }
    if path.first() == Some(&me) {
        path.remove(0);
    }

    let path: Vec<NodeId> = path.into_iter().map(Into::into).collect();
    let path: BoundedVec<NodeId, { hopr_api::types::internal::routing::RoutingOptions::MAX_INTERMEDIATE_HOPS }> =
        match path.try_into() {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(%peer, %error, "recovered loopback path exceeds the max intermediate hops");
                return;
            }
        };

    // A single congestion episode (or a SURB-collapse recheck tick) plausibly flags several peers
    // together. Each one already resolved a genuine, path-validated confirmation by this point, so
    // deferring (not dropping) is what keeps every one of them eventually confirmed instead of
    // losing all but the first to the rate limit.
    if let Some(last) = *last_injected {
        let elapsed = last.elapsed();
        if elapsed < MIN_INJECTION_INTERVAL {
            futures_timer::Delay::new(MIN_INJECTION_INTERVAL - elapsed).await;
        }
    }

    let routing: DestinationRouting =
        hopr_transport_probe::types::TaggedDestinationRouting::loopback(Box::new(me.into()), path).into();
    // Only a successful hand-off consumes the rate-limit window -- a probe that was never
    // enqueued never reaches the network, so it must not make the next peer wait for it too.
    if ping.loopback(routing, path_id) {
        *last_injected = Some(std::time::Instant::now());
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_SURB_RECOVERY_LOOPBACKS.increment();
    }
}

#[cfg(test)]
mod recovery_trigger_tests {
    use hopr_network_graph::FocusRelevance;

    use super::*;

    fn key(seed: u8) -> OffchainPublicKey {
        *OffchainKeypair::from_secret(&[seed; 32])
            .expect("valid secret")
            .public()
    }

    /// A tick stream that never fires: the anomalous-peers source then contributes nothing,
    /// isolating a test to the `recovered_peers` source alone.
    fn no_ticks() -> futures::channel::mpsc::Receiver<()> {
        let (tx, rx) = futures::channel::mpsc::channel(1);
        drop(tx);
        rx
    }

    /// A tick stream that fires `count` times, all already buffered, then closes.
    fn ticks(count: usize) -> futures::channel::mpsc::Receiver<()> {
        let (mut tx, rx) = futures::channel::mpsc::channel(count.max(1));
        for _ in 0..count {
            tx.try_send(()).expect("buffered enough capacity for every tick");
        }
        rx
    }

    #[derive(Clone, Default)]
    struct StubGraph {
        candidates: Vec<(Vec<OffchainPublicKey>, hopr_api::network::PathId, FocusRelevance)>,
        anomalous_peers: Vec<OffchainPublicKey>,
        /// Rotates `anomalous_peers`' starting offset by one on every `surb_anomalous_peers` call,
        /// deterministically. Proves the per-tick cap's fairness without depending on (or baking
        /// into the test) any particular iteration order -- the production `HashSet`-backed
        /// implementation's order is unspecified and varies call to call, so a stub that always
        /// returned the same order would make the cap's fairness argument pass for the wrong
        /// reason. A rotation, unlike a shuffle, keeps the assertions deterministic.
        ///
        /// `Arc`-shared (not a bare atomic) so a test that clones the stub across more than one
        /// `watch_recovery_triggers` call -- to inspect `attempted` in between -- keeps counting
        /// from where the previous call left off, instead of every clone restarting at offset 0.
        /// `Arc`, not `Rc`: a test that spawns the watcher (to measure inter-request timing
        /// precisely) needs the stub to be `Send`.
        rotate_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Every `exits` set `focused_loopback` was ever called with, flattened. Lets a test
        /// observe which peers the per-tick cap actually let through without needing a successful
        /// loopback injection (and the real rate-limit pacing that would come with one) for each.
        attempted: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<OffchainPublicKey>>>,
    }

    impl FocusedLoopback for StubGraph {
        fn focused_loopback(
            &self,
            _hops: usize,
            take_count: Option<usize>,
            exits: &std::collections::HashSet<OffchainPublicKey>,
        ) -> Vec<(Vec<OffchainPublicKey>, hopr_api::network::PathId, FocusRelevance)> {
            self.attempted
                .lock()
                .expect("not poisoned")
                .extend(exits.iter().copied());
            let candidates = self.candidates.clone();
            match take_count {
                Some(n) => candidates.into_iter().take(n).collect(),
                None => candidates,
            }
        }

        fn surb_anomalous_peers(&self) -> Vec<OffchainPublicKey> {
            let peers = &self.anomalous_peers;
            if peers.is_empty() {
                return Vec::new();
            }
            let offset = self.rotate_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % peers.len();
            peers[offset..].iter().chain(peers[..offset].iter()).copied().collect()
        }
    }

    /// `focused_loopback` ranks `Forward` candidates -- any loop with a relay that has a graph
    /// edge into the exit set, wherever that relay sits -- ahead of `Return` candidates, and
    /// always appends `me` as the closing hop. Both candidates below genuinely contain `opk`, so
    /// a `path.contains` check cannot distinguish them; only the second one actually sends over
    /// `opk`'s own egress edge from `me` (the edge that stalled and just recovered), because `opk`
    /// is its *first* relay. This proves two things at once: the emitted path picks the candidate
    /// that crosses the recovered peer's own stalled edge (skipping the higher-ranked one that
    /// merely passes through `opk` later), and it strips `me` before handing the path to
    /// `Pinger::loopback` -- which otherwise appends `me` again as the destination and fails path
    /// validation on every single confirmation probe.
    #[tokio::test]
    async fn emitted_loopback_crosses_the_recovered_peers_own_edge_and_excludes_me() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let other_b = key(3);
        let opk = key(4); // the peer that just recovered

        let graph = StubGraph {
            candidates: vec![
                // Ranked first (Forward): `opk` is reached via `other_a`, so this loop never
                // crosses `opk`'s own egress edge from `me` -- must be skipped despite ranking
                // first.
                (vec![other_a, opk, me], [1u64; 5], FocusRelevance::Forward),
                // Ranked second (Return): `opk` is the first relay, so this loop's first leg is
                // exactly the edge that stalled and recovered -- must be the one picked.
                (vec![opk, other_b, me], [2u64; 5], FocusRelevance::Return),
            ],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        recovered_tx.try_send(PeerId::from(opk))?;
        drop(recovered_tx);

        watch_recovery_triggers(me, graph, ping, recovered_rx, no_ticks()).await;

        let request = tokio::time::timeout(std::time::Duration::from_millis(200), rx.into_stream().next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no loopback request was sent"))?;

        let routing = match request {
            ManualProbeRequest::Loopback(routing, _path_id) => routing,
            ManualProbeRequest::Neighbor(..) => anyhow::bail!("expected a Loopback request"),
        };

        let path = match routing {
            DestinationRouting::Forward {
                forward_options: RoutingOptions::IntermediatePath(path),
                ..
            } => path,
            other => anyhow::bail!("expected an intermediate-path forward routing, got {other:?}"),
        };

        let relays: Vec<NodeId> = path.into_iter().collect();
        assert_eq!(relays, vec![NodeId::from(opk), NodeId::from(other_b)]);

        Ok(())
    }

    /// The crossing candidate is buried well past the first rank, proving the search actually
    /// walks the requested `LOOPBACK_CANDIDATES` candidates rather than only inspecting the
    /// first one -- a stub that ignored `take_count` (or production code that only looked at the
    /// top-ranked candidate) would pass a test with the match in first place just as easily.
    #[tokio::test]
    async fn the_crossing_candidate_is_found_even_when_ranked_well_below_the_top() -> anyhow::Result<()> {
        let me = key(1);
        let opk = key(9); // the peer that just recovered

        let mut candidates = Vec::new();
        for i in 0..5 {
            // None of these five have `opk` as their first relay.
            candidates.push((
                vec![key(100 + i), key(101 + i), me],
                [i as u64; 5],
                FocusRelevance::Forward,
            ));
        }
        // The sixth candidate (index 5, well within LOOPBACK_CANDIDATES's search window) is the
        // only one where `opk` is the first relay, i.e. the only one that crosses its own
        // recovered egress edge.
        candidates.push((vec![opk, key(2), me], [9u64; 5], FocusRelevance::Return));

        let graph = StubGraph {
            candidates,
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        recovered_tx.try_send(PeerId::from(opk))?;
        drop(recovered_tx);

        watch_recovery_triggers(me, graph, ping, recovered_rx, no_ticks()).await;

        let request = tokio::time::timeout(std::time::Duration::from_millis(200), rx.into_stream().next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no loopback request was sent"))?;

        let routing = match request {
            ManualProbeRequest::Loopback(routing, _path_id) => routing,
            ManualProbeRequest::Neighbor(..) => anyhow::bail!("expected a Loopback request"),
        };

        let path = match routing {
            DestinationRouting::Forward {
                forward_options: RoutingOptions::IntermediatePath(path),
                ..
            } => path,
            other => anyhow::bail!("expected an intermediate-path forward routing, got {other:?}"),
        };

        let relays: Vec<NodeId> = path.into_iter().collect();
        assert_eq!(relays, vec![NodeId::from(opk), NodeId::from(key(2))]);

        Ok(())
    }

    /// If none of the ranked candidates actually cross the recovered peer's own egress edge, no
    /// loopback must be sent at all -- sending one anyway would confirm the wrong relay. The second
    /// candidate genuinely contains `opk`, just not as the first relay: a `path.contains` check
    /// would wrongly accept it, which is exactly the defect this fix closes.
    #[tokio::test]
    async fn no_request_is_sent_when_no_candidate_crosses_the_recovered_peer() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let other_b = key(3);
        let opk = key(4);

        let graph = StubGraph {
            candidates: vec![
                (vec![other_a, other_b, me], [1u64; 5], FocusRelevance::Forward),
                (vec![other_a, opk, me], [2u64; 5], FocusRelevance::Forward),
            ],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        recovered_tx.try_send(PeerId::from(opk))?;
        drop(recovered_tx);

        watch_recovery_triggers(me, graph, ping, recovered_rx, no_ticks()).await;

        // `watch_recovery_triggers` already ran to completion above (its one recovered-peer
        // event was processed, then both streams closed): `ping`'s sender is already dropped, so
        // the channel just closes with nothing in it rather than hanging -- a timeout here would
        // indicate something unexpectedly blocking, which is itself worth surfacing as an error.
        let request = tokio::time::timeout(std::time::Duration::from_millis(100), rx.into_stream().next()).await?;
        assert!(
            request.is_none(),
            "no loopback request should be sent when no candidate traverses the recovered peer, got {request:?}"
        );

        Ok(())
    }

    /// A single congestion episode plausibly stalls several peers together, who then recover in
    /// a burst. The rate limit must defer, not drop: both peers eventually get a loopback
    /// request, the second only after the shared minimum-injection window elapses -- losing the
    /// second peer entirely would defeat the feature in exactly the scenario it targets.
    ///
    /// Spawns the watcher so its internal rate-limit wait runs concurrently with this test reading
    /// `rx`. Measuring total elapsed time after the watcher has *already finished* (awaiting it
    /// first, as a naive version of this test would) can't actually tell the gap between the two
    /// requests apart from unrelated work done before or after it -- it would pass even if the
    /// 500 ms were spent somewhere that never gates consecutive requests, or if both injections
    /// were (bug) for the *same* peer. The first-relay check below closes that second gap
    /// directly.
    ///
    /// The elapsed-time clock starts *before* spawning the watcher, not after this test observes
    /// the first request arrive: the watcher's own rate-limit window starts at its internal
    /// `last_injected = Instant::now()`, set while processing the first event, strictly before
    /// this test's `rx.next()` for that same request resolves. Starting the clock after that
    /// point would only ever reduce the measured gap below the window actually enforced
    /// (continuous scheduling/channel-hop time, not negative), as a flaky false failure, not a
    /// false pass -- starting before makes the bound structurally exact in either direction.
    #[tokio::test]
    async fn a_second_peer_recovering_within_the_rate_limit_window_is_deferred_not_dropped() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let other_b = key(3);
        let opk_1 = key(4);
        let opk_2 = key(5);

        let graph = StubGraph {
            candidates: vec![
                (vec![opk_1, other_a, me], [1u64; 5], FocusRelevance::Return),
                (vec![opk_2, other_b, me], [2u64; 5], FocusRelevance::Return),
            ],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        recovered_tx.try_send(PeerId::from(opk_1))?;
        recovered_tx.try_send(PeerId::from(opk_2))?;
        drop(recovered_tx);

        let started = std::time::Instant::now();
        let watcher = tokio::spawn(watch_recovery_triggers(me, graph, ping, recovered_rx, no_ticks()));

        let mut rx = rx.into_stream();
        let first = tokio::time::timeout(std::time::Duration::from_millis(200), rx.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("first loopback request was never sent"))?;

        let second = tokio::time::timeout(std::time::Duration::from_secs(2), rx.next())
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("second loopback request was never sent -- the rate limit must defer, not drop")
            })?;
        let gap = started.elapsed();

        watcher
            .await
            .map_err(|error| anyhow::anyhow!("congestion-recovery watcher task panicked: {error}"))?;

        assert!(
            gap >= std::time::Duration::from_millis(500),
            "the second request must arrive at least one rate-limit window after the watcher started, measured gap \
             was {gap:?}"
        );

        fn first_relay(request: ManualProbeRequest) -> anyhow::Result<NodeId> {
            let routing = match request {
                ManualProbeRequest::Loopback(routing, _path_id) => routing,
                ManualProbeRequest::Neighbor(..) => anyhow::bail!("expected a Loopback request"),
            };
            let path = match routing {
                DestinationRouting::Forward {
                    forward_options: RoutingOptions::IntermediatePath(path),
                    ..
                } => path,
                other => anyhow::bail!("expected an intermediate-path forward routing, got {other:?}"),
            };
            path.into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("loopback path has no relays"))
        }

        assert_eq!(
            first_relay(first)?,
            NodeId::from(opk_1),
            "the first request must name the first peer that recovered"
        );
        assert_eq!(
            first_relay(second)?,
            NodeId::from(opk_2),
            "the second request must name the second peer that recovered, in order -- not the same peer sent twice"
        );

        Ok(())
    }

    /// A peer reported only by `surb_anomalous_peers` -- no congestion-clear event for it at all --
    /// must still get a confirming loopback. This is the trigger a SURB round-trip collapse needs:
    /// the node's own egress write pump never stalled, so the congestion-clear source never fires.
    #[tokio::test]
    async fn a_peer_reported_only_by_surb_anomalous_peers_is_confirmed() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let opk = key(4);

        let graph = StubGraph {
            candidates: vec![(vec![opk, other_a, me], [1u64; 5], FocusRelevance::Return)],
            anomalous_peers: vec![opk],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        // No recovery events, ever: the congestion-clear source closes immediately.
        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        drop(recovered_tx);

        watch_recovery_triggers(me, graph, ping, recovered_rx, ticks(1)).await;

        let request = tokio::time::timeout(std::time::Duration::from_millis(200), rx.into_stream().next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no loopback request was sent"))?;
        assert!(
            matches!(request, ManualProbeRequest::Loopback(..)),
            "expected a Loopback request, got {request:?}"
        );

        Ok(())
    }

    /// A peer recovers through the congestion-clear source and another is flagged anomalous at
    /// nearly the same moment: the shared rate limiter must pace them as one burst, proving the
    /// limiter is genuinely one piece of state rather than one tracker per source.
    #[tokio::test]
    async fn the_rate_limiter_paces_a_burst_spanning_both_trigger_sources() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let other_b = key(3);
        let recovered_opk = key(4);
        let anomalous_opk = key(5);

        let graph = StubGraph {
            candidates: vec![
                (vec![recovered_opk, other_a, me], [1u64; 5], FocusRelevance::Return),
                (vec![anomalous_opk, other_b, me], [2u64; 5], FocusRelevance::Return),
            ],
            anomalous_peers: vec![anomalous_opk],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(4);
        recovered_tx.try_send(PeerId::from(recovered_opk))?;
        drop(recovered_tx);

        let started = std::time::Instant::now();
        watch_recovery_triggers(me, graph, ping, recovered_rx, ticks(1)).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed >= std::time::Duration::from_millis(500),
            "the second injection across sources must wait out the shared rate-limit window, took {elapsed:?}"
        );

        let mut rx = rx.into_stream();
        let first = tokio::time::timeout(std::time::Duration::from_millis(100), rx.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("first loopback request was never sent"))?;
        let second = tokio::time::timeout(std::time::Duration::from_millis(100), rx.next())
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("second loopback request was never sent -- the shared rate limit must defer, not drop")
            })?;

        for request in [first, second] {
            assert!(
                matches!(request, ManualProbeRequest::Loopback(..)),
                "expected a Loopback request, got {request:?}"
            );
        }

        Ok(())
    }

    /// The same peer reappears on `surb_anomalous_peers` across several ticks -- expected, since
    /// its delivery rate does not recover the instant one loopback lands. Each reappearance still
    /// gets a confirming loopback, each at least `MIN_INJECTION_INTERVAL` apart: the rate limiter
    /// is what keeps repeated reports from flooding the peer with probes, not a need to track
    /// "already confirmed" state here.
    #[tokio::test]
    async fn a_peer_reported_on_every_tick_is_repaced_not_reinjected_early() -> anyhow::Result<()> {
        let me = key(1);
        let other_a = key(2);
        let opk = key(4);

        let graph = StubGraph {
            candidates: vec![(vec![opk, other_a, me], [1u64; 5], FocusRelevance::Return)],
            anomalous_peers: vec![opk],
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(1);
        drop(recovered_tx);
        // Three ticks, all already buffered before the task starts: the graph reports the same
        // still-anomalous peer on every single one.
        let surb_anomaly_ticks = ticks(3);

        let started = std::time::Instant::now();
        watch_recovery_triggers(me, graph, ping, recovered_rx, surb_anomaly_ticks).await;
        let elapsed = started.elapsed();

        // Three injections of the same peer, each a full window apart: two gaps outstanding.
        assert!(
            elapsed >= std::time::Duration::from_millis(1000),
            "three repeated reports of the same peer must still be paced a full window apart each, took {elapsed:?}"
        );

        let mut rx = rx.into_stream();
        for _ in 0..3 {
            let request = tokio::time::timeout(std::time::Duration::from_millis(100), rx.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("expected three paced confirmations of the repeated anomalous peer"))?;
            assert!(
                matches!(request, ManualProbeRequest::Loopback(..)),
                "expected a Loopback request, got {request:?}"
            );
        }

        let extra = tokio::time::timeout(std::time::Duration::from_millis(50), rx.next()).await;
        assert!(
            matches!(extra, Err(_) | Ok(None)),
            "no more than three confirmations should have been sent for three ticks, got {extra:?}"
        );

        Ok(())
    }

    /// Only the first `MAX_ANOMALOUS_PEERS_PER_TICK` peers of a single tick's snapshot are
    /// considered. The peers within the cap have no loopback candidate at all, and the one peer
    /// beyond it does -- so the cap's presence is directly observable: a request is sent only if
    /// the excess peer was (wrongly) reached despite the cap.
    ///
    /// Relies on `StubGraph::surb_anomalous_peers` returning `anomalous_peers` starting at
    /// rotation offset 0, true only because this is the first (and only) call on this freshly
    /// constructed stub -- a second call, or driving more than one tick, would rotate `beyond_cap`
    /// into the cap's window and invalidate the setup below.
    #[tokio::test]
    async fn only_the_batch_cap_worth_of_anomalous_peers_is_considered_per_tick() -> anyhow::Result<()> {
        let me = key(1);
        let other = key(2);
        let beyond_cap = key(200); // has a candidate, but must never be reached

        let mut anomalous_peers: Vec<OffchainPublicKey> =
            (0..MAX_ANOMALOUS_PEERS_PER_TICK as u8).map(|i| key(10 + i)).collect();
        anomalous_peers.push(beyond_cap);

        let graph = StubGraph {
            candidates: vec![(vec![beyond_cap, other, me], [1u64; 5], FocusRelevance::Return)],
            anomalous_peers,
            ..Default::default()
        };

        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
        let ping = Pinger::new(PingConfig::default(), tx);

        let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(1);
        drop(recovered_tx);

        watch_recovery_triggers(me, graph, ping, recovered_rx, ticks(1)).await;

        let request = tokio::time::timeout(std::time::Duration::from_millis(100), rx.into_stream().next()).await?;
        assert!(
            request.is_none(),
            "the peer beyond the per-tick cap must not be considered, got {request:?}"
        );

        Ok(())
    }

    /// The batch cap's fairness ("a peer left over this tick is still anomalous and is
    /// reconsidered next tick") only holds if `surb_anomalous_peers`'s order is effectively random
    /// across calls, as production's `HashSet`-backed implementation's is -- not because of any
    /// stated ordering guarantee. `StubGraph` here rotates its peer list's starting offset by one
    /// on every call (deterministic, not a real shuffle, so this stays reliable rather than flaky)
    /// precisely to prove the cap doesn't secretly depend on a stable order: with no candidates at
    /// all, `confirm_recovered_peer` returns immediately after consulting `focused_loopback` (never
    /// touching the shared rate limiter), so every one of more than a cap's worth of peers can be
    /// driven through many ticks fast, and every single one must eventually be attempted.
    ///
    /// Driven as two separate `watch_recovery_triggers` calls against clones of the same
    /// (`Rc`-shared) stub, not one: a single combined run would prove "eventually everyone is
    /// attempted", which would pass just as well with no cap at all. Checking `attempted`'s size
    /// after exactly the first tick ties the assertion to the cap itself, not just to enough
    /// ticks having elapsed.
    #[tokio::test]
    async fn every_peer_beyond_the_cap_is_eventually_reached_across_enough_ticks() -> anyhow::Result<()> {
        let me = key(1);
        let anomalous_peers: Vec<OffchainPublicKey> = (0..MAX_ANOMALOUS_PEERS_PER_TICK as u8 + 4)
            .map(|i| key(10 + i))
            .collect();

        let graph = StubGraph {
            // No candidates: every peer the cap lets through reaches `focused_loopback` (recorded
            // in `attempted`) and then returns without a loopback, keeping this fast regardless of
            // how many peers and ticks are involved.
            anomalous_peers: anomalous_peers.clone(),
            ..Default::default()
        };
        let attempted = graph.attempted.clone();

        {
            let (tx, _rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
            let ping = Pinger::new(PingConfig::default(), tx);
            let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(1);
            drop(recovered_tx);
            watch_recovery_triggers(me, graph.clone(), ping, recovered_rx, ticks(1)).await;
        }
        assert_eq!(
            attempted.lock().expect("not poisoned").len(),
            MAX_ANOMALOUS_PEERS_PER_TICK,
            "a single tick must attempt exactly the cap's worth of peers, no more"
        );

        // The remaining ticks, continuing the same (`Arc`-shared) rotation state: one tick per
        // peer in total guarantees every rotation offset occurs at least once, so every peer
        // excluded from the first tick's window falls inside one of these instead -- each is
        // excluded from only `anomalous_peers.len() - MAX_ANOMALOUS_PEERS_PER_TICK` of the
        // possible offsets, never all of them.
        {
            let (tx, _rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(4);
            let ping = Pinger::new(PingConfig::default(), tx);
            let (recovered_tx, recovered_rx) = crossfire::mpsc::bounded_async::<PeerId>(1);
            drop(recovered_tx);
            watch_recovery_triggers(me, graph.clone(), ping, recovered_rx, ticks(anomalous_peers.len() - 1)).await;
        }

        let attempted = attempted.lock().expect("not poisoned");
        for peer in &anomalous_peers {
            assert!(
                attempted.contains(peer),
                "peer {peer:?} was never reached across {} ticks -- the cap must rotate, not repeat the same subset",
                anomalous_peers.len()
            );
        }

        Ok(())
    }
}

#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, strum::Display)]
pub enum HoprTransportProcess {
    #[strum(to_string = "component responsible for the transport medium (libp2p swarm)")]
    Medium,
    #[strum(to_string = "HOPR packet pipeline ({0})")]
    Pipeline(protocol::PacketPipelineProcesses),
    #[strum(to_string = "session manager sub-process #{0}")]
    SessionsManagement(usize),
    #[strum(to_string = "network probing sub-process: {0}")]
    Probing(hopr_transport_probe::HoprProbeProcess),
    #[cfg(feature = "runtime-tokio")]
    #[strum(to_string = "path cache refresh")]
    PathRefresh,
    #[strum(to_string = "pix protocol event transformation")]
    PixEvents,
    #[strum(to_string = "sync of outgoing ticket indices")]
    OutgoingIndexSync,
    #[strum(to_string = "periodic protocol counter flush")]
    CounterFlush,
    /// Periodically reports SURB round-trip counts into the network graph.
    SurbFlush,
    #[strum(to_string = "ack silence detector (shadow)")]
    AckSilence,
    #[strum(to_string = "mixer→wire forwarder")]
    MixerForwarder,
    /// Watches both SURB-collapse recovery triggers -- a peer whose egress congestion just
    /// cleared, and a recurring recheck of peers the graph still reports as SURB-anomalous -- and
    /// fires a targeted confirming loopback through each, so the channel graph's starvation
    /// verdict on it clears faster than the natural background-prober schedule would.
    #[strum(to_string = "SURB-collapse recovery trigger")]
    SurbRecoveryProbe,
    #[cfg(feature = "capture")]
    #[strum(to_string = "packet capture")]
    Capture,
}

/// Classifies probes and dispatches session traffic while retaining each packet's context.
/// Unrelated data reaches the application sink; a closed sink does not stop ingress.
async fn dispatch_incoming_messages<G, In, Out>(
    rx_from_protocol: In,
    probe_classifier: hopr_transport_probe::ProbeClassifierState<G>,
    unresolved_routing_msg_tx_for_task: HoprMessageSender,
    smgr: Arc<HoprSessionManager>,
    on_incoming_data_tx: Out,
) where
    G: NetworkGraphUpdate + Clone + Send + Sync + 'static,
    In: futures::Stream<Item = trace_context::WithContext<(HoprPseudonym, ApplicationDataIn)>>,
    Out: futures::Sink<ApplicationDataIn> + Unpin,
{
    rx_from_protocol
        .filter_map(move |message| {
            let classifier = probe_classifier.clone();
            let push = unresolved_routing_msg_tx_for_task.clone();
            let (value, span) = message.into_parts();
            let output_span = span.clone();
            async move {
                match classifier.classify(push, value.0, value.1).await {
                    hopr_transport_probe::ProbeDispatch::Consumed => None,
                    hopr_transport_probe::ProbeDispatch::Passthrough(pseudonym, data) => {
                        Some(trace_context::WithContext::new((pseudonym, data), output_span))
                    }
                }
            }
            .instrument(span)
        })
        .filter_map(move |message| {
            let ((pseudonym, data), span) = message.into_parts();
            let _entered = span.enter();
            let _dispatch = tracing::debug_span!("session.dispatch").entered();
            hopr_transport_session::counters::DISPATCH_MESSAGE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // `dispatch_message` is synchronous (moka::sync + crossfire try_send) and
            // never yields; the locks it takes, the forward receipts' among them, are
            // held briefly. However, the crossfire stream that feeds
            // this loop does not participate in tokio's cooperative budget, so
            // `future::ready` — which is always Poll::Ready — would let this task
            // monopolize its worker thread under a saturated inbound queue (Processed
            // items are filtered to None before the fold's tx.send().await, the only
            // other suspension point on the hot path). Calling consume_budget() here
            // integrates this loop into tokio's coop scheduler: it is a cheap
            // thread-local decrement on the fast path and only actually yields
            // (~every 128 polls) when the budget is exhausted, giving co-located
            // tasks (including the SPHINX-crypto Rayon pipeline) a chance to run.
            let result = match smgr.dispatch_message(pseudonym, data) {
                Ok(DispatchResult::Processed) => {
                    tracing::trace!("message dispatch completed");
                    None
                }
                Ok(DispatchResult::Unrelated(data)) => {
                    tracing::trace!("unrelated message dispatch completed");
                    Some(data)
                }
                // Benign drop: the session's sink has closed, its inbox is momentarily
                // full (backpressure), or the session is already deregistered. Counted
                // in the session manager and logged quietly here so a departing
                // counterparty cannot spam ERROR once per in-flight packet.
                Ok(DispatchResult::Dropped(reason)) => {
                    tracing::trace!(?reason, "dropped session packet");
                    None
                }
                Err(error) => {
                    tracing::error!(%error, "error while dispatching packet in the session manager");
                    None
                }
            };
            drop(_dispatch);
            drop(_entered);
            async move {
                hopr_utils::runtime::prelude::consume_budget().await;
                result
            }
            .instrument(span)
        })
        .fold(on_incoming_data_tx, |mut tx, data| async move {
            if tx.send(data).await.is_err() {
                tracing::error!(
                    task = %HoprTransportProcess::SessionsManagement(0),
                    "incoming-data channel disconnected — dropping unrelated packet; \
                     HoprSocket must be consumed or drained by the caller"
                );
            }
            tx
        })
        .await;
}

/// HOPR protocol specific instantiation of the SessionManager.
type HoprSessionManager = SessionManager<HoprMessageSender>;

/// Allows configuration of one specific [`HoprSession`].
///
/// The configurator does not prevent the Session from being closed
/// or the Session manager from being dropped.
#[derive(Debug, Clone)]
pub struct HoprSessionConfigurator {
    id: SessionId,
    /// The slot instance of the Session this configurator was handed out with, so that none of its
    /// operations can reach a successor that has since taken the same (reused) pseudonym: they fail
    /// as for a non-existing Session, and [`close`](Self::close) returns `false`.
    instance: Option<u64>,
    // Makes sure configurator does not extend lifetime of the SessionManager.
    smgr: std::sync::Weak<HoprSessionManager>,
}

impl HoprSessionConfigurator {
    /// [`SessionId`] of the session this object can configure.
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Sends a Session Keep-Alive packet over the Session.
    ///
    /// NOTE: This usually carries at least 2 SURBs on the HOPR protocol level and can be
    /// used for manual SURB balancing.
    ///
    /// NOTE: The keep-alive is marked as a manual ping, so the other side does not take it for a sign
    /// that this Session runs a SURB balancer: an Exit that receives it does not start its SURB-level
    /// reports or the reserve it keeps for them. A Session without a SURB balancer can ping without
    /// being sent reports it does not read. An Exit that predates the mark still starts them.
    ///
    /// NOTE: This operation only sends the Session Keep-Alive packet and **DOES NOT** guarantee the other side
    /// has received it.
    pub async fn ping(&self) -> errors::Result<()> {
        let smgr = self
            .smgr
            .upgrade()
            .ok_or(HoprTransportError::Other(anyhow::anyhow!("session manager is dropped")))?;
        match self.instance {
            Some(instance) => smgr.ping_session_instance(&self.id, instance).await?,
            None => smgr.ping_session(&self.id).await?,
        }
        Ok(())
    }

    /// Gets the configuration of the SURB balancer.
    ///
    /// Returns an error if the Session is closed, the Session manager is gone.
    ///
    /// Returns `Ok(None)` if the Session has been created without a SURB balancer.
    pub fn get_surb_balancer_config(&self) -> errors::Result<Option<SurbBalancerConfig>> {
        let smgr = self
            .smgr
            .upgrade()
            .ok_or(HoprTransportError::Other(anyhow::anyhow!("session manager is dropped")))?;
        Ok(match self.instance {
            Some(instance) => smgr.get_surb_balancer_config_instance(&self.id, instance)?,
            None => smgr.get_surb_balancer_config(&self.id)?,
        })
    }

    /// Updates the configuration of the SURB balancer.
    ///
    /// Returns an error if the Session is closed, the Session manager is gone, or the
    /// Session has been created without a SURB balancer.
    pub fn update_surb_balancer_config(&self, config: SurbBalancerConfig) -> errors::Result<()> {
        let smgr = self
            .smgr
            .upgrade()
            .ok_or(HoprTransportError::Other(anyhow::anyhow!("session manager is dropped")))?;
        match self.instance {
            Some(instance) => smgr.update_surb_balancer_config_instance(&self.id, instance, config)?,
            None => smgr.update_surb_balancer_config(&self.id, config)?,
        }
        Ok(())
    }

    /// Explicitly closes the underlying Session in the [`SessionManager`].
    ///
    /// Returns `true` if the session was found and closed, `false` if it was
    /// already gone (or the manager is dropped). Frees the per-session state
    /// (frame reassembly buffers, control channels, …) immediately rather than
    /// waiting for the manager's idle-timeout eviction.
    ///
    /// Closes only the Session this configurator belongs to: if its pseudonym has meanwhile been
    /// taken by a successor Session, that one is left alone and `false` is returned.
    pub fn close(&self) -> bool {
        match (self.smgr.upgrade(), self.instance) {
            (Some(smgr), Some(instance)) => smgr.close_session_instance(&self.id, instance),
            (Some(smgr), None) => smgr.close_session(&self.id),
            (None, _) => false,
        }
    }
}

/// Filters loopback probes out for non-relaying nodes: a loopback through another non-relaying node
/// cannot be forwarded and its failure would degrade the intermediate edge scores.
struct RelayingProbes<C> {
    inner: C,
    allow_loopback: bool,
}

impl<C: ProbingTrafficGeneration> ProbingTrafficGeneration for RelayingProbes<C> {
    fn build(&self) -> futures::stream::BoxStream<'static, hopr_api::ct::ProbeRouting> {
        use futures::StreamExt;
        let probes = self.inner.build();
        if self.allow_loopback {
            probes
        } else {
            probes
                .filter_map(|route| {
                    futures::future::ready((!matches!(route, hopr_api::ct::ProbeRouting::Looping(_))).then_some(route))
                })
                .boxed()
        }
    }
}

/// Interface into the physical transport mechanism allowing all off-chain HOPR-related tasks on
/// the transport.
pub struct HoprTransport<Chain, Graph, Net> {
    packet_key: OffchainKeypair,
    chain_key: ChainKeypair,
    chain_api: Chain,
    ping: Arc<OnceLock<Pinger>>,
    network: Arc<OnceLock<Net>>,
    graph: Graph,
    path_planner: PathPlanner<MemorySurbStore, Chain, HoprGraphPathSelector<Graph>>,
    /// SURB round-trip counters and per-relayer health, shared with the planner.
    surb_round_trips: protocol::surb_telemetry::SurbRoundTripRegistry,
    my_multiaddresses: Vec<Multiaddr>,
    smgr: Arc<HoprSessionManager>,
    session_telemetry_tag_allocator: Arc<dyn hopr_transport_tag_allocator::TagAllocator + Send + Sync>,
    probing_tag_allocator: Arc<dyn hopr_transport_tag_allocator::TagAllocator + Send + Sync>,
    /// Sets the rate of generated probes while the probe process runs.
    probe_control: ProbeControl,
    counters: PeerProtocolCounterRegistry,
    cfg: HoprProtocolConfig,
}

impl<Chain, Graph, Net> HoprTransport<Chain, Graph, Net>
where
    Chain: ChainReadChannelOperations
        + ChainReadAccountOperations
        + ChainWriteTicketOperations
        + ChainKeyOperations
        + ChainReadTicketOperations
        + ChainValues
        + Clone
        + Send
        + Sync
        + 'static,
    Graph: NetworkGraphView<NodeId = OffchainPublicKey>
        + NetworkGraphUpdate
        + hopr_api::graph::NetworkGraphWrite<NodeId = OffchainPublicKey>
        + hopr_api::graph::NetworkGraphTraverse<NodeId = OffchainPublicKey>
        + Clone
        + Send
        + Sync
        + 'static,
    <Graph as NetworkGraphView>::Observed: hopr_api::graph::traits::EdgeObservableRead + Send,
    <Graph as hopr_api::graph::NetworkGraphTraverse>::Observed:
        hopr_api::graph::traits::EdgeObservableRead + Send + 'static,
    <Graph as hopr_api::graph::NetworkGraphWrite>::Observed: hopr_api::graph::traits::EdgeObservableWrite + Send,
    Net: NetworkView + NetworkStreamControl + Clone + Send + Sync + 'static,
{
    pub fn new(
        identity: (&ChainKeypair, &OffchainKeypair),
        resolver: Chain,
        graph: Graph,
        my_multiaddresses: Vec<Multiaddr>,
        cfg: HoprProtocolConfig,
    ) -> errors::Result<Self> {
        // Validated at the constructor boundary, because this is the boundary. The shared node
        // builder does validate before all four of its build methods reach here, but this function is
        // `pub`, and a direct caller then skips every relational check on the way in — including
        // `validate_pix_supervision_pairing`, which is a schema-level validator on
        // `HoprProtocolConfig` and so is not reached by validating any single field.
        //
        // `run_inner` validates `self.cfg.pix` alone, which is the narrower of the two: it cannot see
        // the supervisor-against-reconstructor pairing, and it runs at Session establishment rather
        // than at construction — long after a caller could have been told.
        validator::Validate::validate(&cfg)
            .map_err(|error| HoprTransportError::Api(format!("invalid protocol configuration: {error}")))?;

        let me_offchain = *identity.1.public();
        let planner_config = cfg.path_planner;
        let selector = HoprGraphPathSelector::new(
            me_offchain,
            graph.clone(),
            planner_config.max_cached_paths,
            planner_config.edge_penalty,
            planner_config.min_ack_rate,
            planner_config.min_paths_anonymity_floor,
        );

        let tag_allocators = hopr_transport_tag_allocator::create_allocators_from_config(&cfg.session.tag_allocator)?;

        let mut session_telemetry_tag_allocator = None;
        let mut probing_tag_allocator = None;
        for (usage, alloc) in tag_allocators {
            match usage {
                hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry => {
                    session_telemetry_tag_allocator = Some(alloc)
                }
                hopr_transport_tag_allocator::Usage::ProvingTelemetry => probing_tag_allocator = Some(alloc),
            }
        }
        let session_telemetry_tag_allocator = session_telemetry_tag_allocator
            .ok_or_else(|| HoprTransportError::Api("session telemetry tag allocator missing".into()))?;
        let probing_tag_allocator =
            probing_tag_allocator.ok_or_else(|| HoprTransportError::Api("probing tag allocator missing".into()))?;

        // A pseudonym's SURB ring buffer is dropped once no SURBs have arrived for
        // `pseudonyms_lifetime` (600 s by default), which is the point at which that pseudonym's
        // return path becomes permanently unresolvable. Nothing else in the node can be made to
        // reach that state on a test timescale — the Session slot is evicted for idleness long
        // before it — so without a way to shorten this timer, the behaviour past it is not
        // observable end-to-end at all. Floored at the same `MINIMUM_SURB_LIFETIME` the config
        // validator enforces, so this cannot reach a value the config file could not also express.
        let surb_store_cfg = hopr_protocol_hopr::SurbStoreConfig {
            pseudonyms_lifetime: std::env::var("HOPR_INTERNAL_SURB_PSEUDONYM_LIFETIME_MS")
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_millis)
                .map(|d| d.max(hopr_protocol_hopr::MINIMUM_SURB_LIFETIME))
                .unwrap_or(cfg.packet.surb_store.pseudonyms_lifetime),
            ..cfg.packet.surb_store
        };

        // The race telemetry reads a reply's lateness by the SURB a replier spends first, which FIFO, the
        // only pop order, makes the older of the two.
        //
        // The pending maps are bounded by the byte budget the operator sets, per map, so the pair's
        // worst case is twice it; see `SurbRoundTripRegistry::with_budget`.
        let surb_round_trips =
            protocol::surb_telemetry::SurbRoundTripRegistry::with_budget(cfg.packet.surb_store.pending_surb_max_bytes)
                .with_forward_receipts(cfg.session.forward_receipts);
        let forward_receipts = surb_round_trips.forward().cloned();
        let path_planner = PathPlanner::new(
            me_offchain,
            MemorySurbStore::new(surb_store_cfg),
            resolver.clone(),
            selector,
            planner_config,
        );
        let path_planner = match forward_receipts {
            Some(forward) => {
                path_planner.with_forward_exclusions(Arc::new(move |exit| forward.excluded_relayers(exit)))
            }
            None => path_planner,
        };

        // Bound before the struct literal rather than inside it so `set_surb_admission` below can
        // reach the manager: the seam depends on `path_planner`, which does not exist inside the
        // literal, and `HoprTransport` has no way to reach its own `smgr` mid-construction.
        let smgr = Arc::new(SessionManager::new(SessionManagerConfig {
            frame_mtu: std::env::var("HOPR_SESSION_FRAME_SIZE")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or_else(|| SessionManagerConfig::default().frame_mtu)
                .max(SESSION_MTU),
            max_frame_timeout: std::env::var("HOPR_SESSION_FRAME_TIMEOUT_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok().map(Duration::from_millis))
                .unwrap_or_else(|| SessionManagerConfig::default().max_frame_timeout)
                .max(Duration::from_millis(100)),
            max_frames_behind_gap: cfg.session.max_frames_behind_gap,
            max_buffered_segments: std::env::var("HOPR_SESSION_MAX_BUFFERED_SEGMENTS")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or_else(|| SessionManagerConfig::default().max_buffered_segments),
            initiation_timeout_base: SESSION_INITIATION_TIMEOUT_BASE,
            initiation_resend_interval: SESSION_INITIATION_RESEND_INTERVAL,
            max_initiation_resends: SESSION_INITIATION_MAX_RESENDS,
            idle_timeout: cfg.session.idle_timeout,
            balancer_sampling_interval: cfg.session.balancer_sampling_interval,
            initial_return_session_egress_rate: 10,
            minimum_surb_buffer_duration: cfg.session.balancer_minimum_surb_buffer_duration,
            maximum_surb_buffer_size: surb_buffer_target_ceiling(cfg.packet.surb_store.rb_capacity),
            // The lower bound is enforced once in `SessionManager::new` via
            // `MIN_SURB_BUFFER_NOTIFICATION_PERIOD`; don't duplicate that floor as a literal here.
            surb_balance_notify_period: std::env::var("HOPR_SESSION_SURB_BALANCE_NOTIFY_PERIOD_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .map(|ms| Some(Duration::from_millis(ms)))
                .unwrap_or(cfg.session.surb_balance_notify_period),
            surb_degraded_notify_period: surb_degraded_notify_period_override(
                std::env::var(SURB_DEGRADED_NOTIFY_PERIOD_ENV).ok().as_deref(),
                cfg.session.surb_degraded_notify_period,
            ),
            surb_idle_notify_period: cfg.session.surb_idle_notify_period,
            surb_target_notify: cfg.session.surb_target_notify,
            refusal_reply_budget: cfg.session.refusal_reply_budget,
            maximum_sessions: cfg.session.maximum_managed_sessions,
            reserved_outgoing_sessions: cfg.session.reserved_outgoing_sessions,
            exit_egress_buffer_cap: cfg
                .session
                .exit_egress_buffer_cap
                .unwrap_or(hopr_transport_session::DEFAULT_EXIT_EGRESS_BUFFER_CAP),
            pix_config: cfg.incoming_session_pix_config.clone(),
            max_ssas_per_ssa_request: cfg.pix.max_ssas_per_request,
            // Threaded rather than re-derived in the session crate: the deferred retire of a closing
            // Session's SURB admission has to wait out this window, and it is the operator's own
            // pipeline setting here that decides how long that is.
            surb_resolution_wait: crate::path::resolve::surb_resolution_wait(cfg.packet.pipeline.surb_resolution_wait),
            forward_receipts: cfg.session.forward_receipts,
            ..Default::default()
        }));

        // Wire the SURB-store admission seam: without it, every Session's SURBs — established or
        // not — land in the store's quarantine class and are capped and expired like any
        // unauthenticated peer's (hoprnet#8515). The `let _ =` matches the seam's contract: the
        // manager is freshly constructed here, so nothing can have set it yet.
        let _ = smgr.set_surb_admission(Arc::new(StoreSurbAdmission {
            store: path_planner.surb_store.clone(),
            round_trips: surb_round_trips.clone(),
        }));

        // Every SURB is counted as the store takes it in, before it can be refused or evicted. The store is
        // freshly constructed here, so nothing can have set its observer yet.
        let _ = forward_shareless_surbs(&path_planner.surb_store, &smgr, |smgr, pseudonym, count| {
            smgr.note_shareless_surbs(pseudonym, count)
        });

        if let Some(forward) = surb_round_trips.forward() {
            let _ = smgr.set_forward_receipt_sink(forward.clone());
        }

        // The store's admitted class cannot see the session config, so the invariant that it must
        // hold every Session that can be managed at once is checked here, where both figures are in
        // scope. Violating it does not break the node — quarantine still resolves the SURBs — but
        // the excess Sessions would silently fall back to the 16-SURB cap, so it is surfaced loudly
        // rather than left to be diagnosed from eviction metrics later.
        if cfg.packet.surb_store.admitted_max_pseudonyms < cfg.session.maximum_managed_sessions {
            tracing::error!(
                admitted_max_pseudonyms = cfg.packet.surb_store.admitted_max_pseudonyms,
                maximum_managed_sessions = cfg.session.maximum_managed_sessions,
                "SURB store admitted capacity is smaller than the maximum number of managed sessions — sessions \
                 beyond the store's admitted capacity will lose their SURB return path"
            );
        }

        Ok(Self {
            packet_key: identity.1.clone(),
            chain_key: identity.0.clone(),
            ping: Arc::new(OnceLock::new()),
            network: Arc::new(OnceLock::new()),
            graph,
            path_planner,
            surb_round_trips,
            my_multiaddresses,
            smgr,
            chain_api: resolver,
            session_telemetry_tag_allocator,
            probing_tag_allocator,
            probe_control: ProbeControl::default(),
            counters: PeerProtocolCounterRegistry::default(),
            cfg,
        })
    }

    /// Attach a path, search and SURB observer before starting transport.
    /// Cloned planner state is detached so existing users keep their observer.
    pub fn with_observer(mut self, observer: TransportObserver) -> Self {
        self.path_planner.configure_selector(|selector| {
            *selector = selector.clone().with_observer(observer.clone());
        });
        self.path_planner = self.path_planner.with_observer(observer.clone());
        self.surb_round_trips = self.surb_round_trips.with_observer(observer);
        self
    }

    /// Execute all processes of the [`HoprTransport`] object as a **Relay** node.
    ///
    /// Relay nodes run the full packet pipeline including incoming ticket/acknowledgement
    /// processing and require a [`futures::Sink`] for ticket events as well as an
    /// `on_incoming_session` channel from the SessionManager (they can accept incoming sessions).
    ///
    /// The Relay node may also opt in to allow itself to use the PIX protocol by setting
    /// the `exit_ack_share` if it wishes to also act as an Exit node.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_relay<T, TFact, Ct, PixEvt>(
        &self,
        cover_traffic: Ct,
        network: Net,
        network_process: BoxedProcessFn,
        ticket_events: T,
        unacked_value_ledger: std::sync::Arc<hopr_protocol_hopr::UnackedValueLedger>,
        ticket_factory: TFact,
        exit_ack_share: Option<PixEvt>,
        on_incoming_session: Sender<IncomingSession>,
        on_session_admission: Option<SessionAdmissionSink>,
    ) -> errors::Result<(
        HoprSocket<futures::stream::BoxStream<'static, ApplicationDataIn>, HoprMessageSender>,
        AbortableList<HoprTransportProcess>,
    )>
    where
        T: futures::Sink<hopr_api::node::TicketEvent> + Clone + Send + Unpin + 'static,
        T::Error: std::error::Error + Clone + Send,
        Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        TFact: TicketFactory + Clone + Send + Sync + 'static,
        PixEvt: futures::Sink<PixEvent> + Clone + Unpin + Send + 'static,
        PixEvt::Error: std::error::Error + Clone + Sync + Send + 'static,
        Graph: FocusedLoopback,
    {
        self.run_inner(
            protocol::NodeType::Relay,
            cover_traffic,
            network,
            network_process,
            ticket_events,
            Some(unacked_value_ledger),
            ticket_factory,
            exit_ack_share,
            Some(on_incoming_session),
            on_session_admission,
        )
        .await
    }

    /// Execute all processes of the [`HoprTransport`] object as an **Exit** (destination) node.
    ///
    /// Exit nodes do not process tickets but keep the incoming acknowledgement
    /// pipeline running and can accept incoming sessions via SessionManager.
    ///
    /// The Exit nodes also work with the PIX protocol, so they process incoming acknowledgements
    /// to decrypt PIX shares.
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a distinct wiring point supplied by hopr-lib"
    )]
    pub async fn run_exit<TFact, Ct, PixEvt>(
        &self,
        cover_traffic: Ct,
        network: Net,
        network_process: BoxedProcessFn,
        ticket_factory: TFact,
        pix_events: Option<PixEvt>,
        on_incoming_session: Sender<IncomingSession>,
        on_session_admission: Option<SessionAdmissionSink>,
    ) -> errors::Result<(
        HoprSocket<futures::stream::BoxStream<'static, ApplicationDataIn>, HoprMessageSender>,
        AbortableList<HoprTransportProcess>,
    )>
    where
        Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        TFact: TicketFactory + Clone + Send + Sync + 'static,
        PixEvt: futures::Sink<PixEvent> + Clone + Unpin + Send + 'static,
        PixEvt::Error: std::error::Error + Clone + Sync + Send + 'static,
        Graph: FocusedLoopback,
    {
        self.run_inner(
            protocol::NodeType::Exit,
            cover_traffic,
            network,
            network_process,
            futures::sink::drain(),
            None,
            ticket_factory,
            pix_events,
            Some(on_incoming_session),
            on_session_admission,
        )
        .await
    }

    /// Execute all processes of the [`HoprTransport`] object as an **Entry** (source) node.
    ///
    /// Entry nodes do not process tickets, do not start the incoming acknowledgement
    /// pipeline, and do not accept incoming sessions — therefore, they require neither a
    /// `ticket_events` sink nor an `on_incoming_session` channel.
    pub async fn run_entry<TFact, Ct, PixEvt>(
        &self,
        cover_traffic: Ct,
        network: Net,
        network_process: BoxedProcessFn,
        ticket_factory: TFact,
        pix_events: Option<PixEvt>,
    ) -> errors::Result<(
        HoprSocket<futures::stream::BoxStream<'static, ApplicationDataIn>, HoprMessageSender>,
        AbortableList<HoprTransportProcess>,
    )>
    where
        Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        TFact: TicketFactory + Clone + Send + Sync + 'static,
        PixEvt: futures::Sink<PixEvent> + Clone + Unpin + Send + 'static,
        PixEvt::Error: std::error::Error + Clone + Sync + Send + 'static,
        Graph: FocusedLoopback,
    {
        self.run_inner(
            protocol::NodeType::Entry,
            cover_traffic,
            network,
            network_process,
            futures::sink::drain(),
            None,
            ticket_factory,
            pix_events,
            None,
            None,
        )
        .await
    }

    /// Internal worker driving all node-type variants of `HoprTransport::run_*`.
    ///
    /// Branches on `role`:
    /// - [`protocol::NodeType::Relay`]: full packet pipeline + SessionManager.
    /// - [`protocol::NodeType::Exit`]: ack-drain pipeline + incoming Sessions.
    /// - [`protocol::NodeType::Entry`]: no ack pipeline, no incoming Sessions.
    #[allow(clippy::too_many_arguments)]
    async fn run_inner<T, TFact, Ct, PixEvt>(
        &self,
        role: protocol::NodeType,
        cover_traffic: Ct,
        network: Net,
        network_process: BoxedProcessFn,
        ticket_events: T,
        unacked_value_ledger: Option<std::sync::Arc<hopr_protocol_hopr::UnackedValueLedger>>,
        ticket_factory: TFact,
        exit_ack_share: Option<PixEvt>,
        on_incoming_session: Option<Sender<IncomingSession>>,
        on_session_admission: Option<SessionAdmissionSink>,
    ) -> errors::Result<(
        HoprSocket<futures::stream::BoxStream<'static, ApplicationDataIn>, HoprMessageSender>,
        AbortableList<HoprTransportProcess>,
    )>
    where
        T: futures::Sink<hopr_api::node::TicketEvent> + Clone + Send + Unpin + 'static,
        T::Error: std::error::Error + Clone + Send,
        Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        TFact: TicketFactory + Clone + Send + Sync + 'static,
        PixEvt: futures::Sink<PixEvent> + Clone + Unpin + Send + 'static,
        PixEvt::Error: std::error::Error + Clone + Sync + Send + 'static,
        // Scoped to this method rather than the whole impl block: only the congestion-clear
        // recovery trigger needs a concrete loopback-path-generation capability, and a `Graph`
        // mock used elsewhere for `HoprTransport<Chain, Graph, Net>` need not implement it.
        Graph: FocusedLoopback,
    {
        let mut processes = AbortableList::<HoprTransportProcess>::default();

        let (unresolved_routing_msg_tx, unresolved_routing_msg_rx) = bounded_sink_channel::<
            trace_context::WithContext<(DestinationRouting, ApplicationDataOut)>,
        >(MAXIMUM_MSG_OUTGOING_BUFFER_SIZE);
        let unresolved_routing_msg_tx = trace_context::ContextSender::new(unresolved_routing_msg_tx);

        // The probe lane. Session data and pongs keep the lane above; only outgoing probes enter
        // this one, so a probe round cannot delay session packets. The depth is tracked on both
        // endpoints, because the scheduler needs no accounting of its own for the gauge.
        let (probe_msg_tx, probe_msg_rx) = bounded_sink_channel::<
            trace_context::WithContext<(DestinationRouting, ApplicationDataOut)>,
        >(self.cfg.output_priority.probe_lane_capacity);
        let probe_lane_depth = output_priority::LaneDepth::default();
        let probe_msg_tx = output_priority::DepthSink::new(
            trace_context::ContextSender::new(probe_msg_tx),
            probe_lane_depth.clone(),
        );
        let probe_msg_rx = output_priority::DepthStream::new(probe_msg_rx, probe_lane_depth);

        // -- transport medium

        let transport_network = network;
        let transport_layer_process = network_process;

        let msg_codec = crate::protocol::HoprBinaryCodec {};
        // Peers whose egress congestion just cleared, so a targeted loopback can confirm
        // recovery immediately rather than waiting for the next scheduled background probe.
        // Capacity 128 with `try_send` on the producer side: once 128 recovery events are queued
        // without `watch_recovery_triggers` draining them, further ones are dropped for good (a
        // debug log only, no retry -- the stall marker that would re-arm them is already consumed
        // before the `try_send`) rather than applying backpressure to the egress write pump.
        let (recovered_peers_tx, recovered_peers_rx) = crossfire::mpsc::bounded_async::<PeerId>(128);
        let (wire_msg_tx, wire_msg_rx) = protocol::stream::process_stream_protocol(
            msg_codec,
            transport_network.clone(),
            self.cfg.stream,
            Some(recovered_peers_tx),
        )
        .await?;

        // Shared mixing channel: all per-destination clones of `mixing_channel_tx` push into one
        // heap, so cross-destination packets are mixed together rather than each destination
        // getting its own independent delay queue. The single forwarder task owns the receiver
        // (and therefore the heap timer) — no per-clone waker coordination is needed.
        let mixer_cfg = self.cfg.mixer;
        // The mixer implementation is selected at runtime from `mixer_cfg.mixer_type`; every
        // engine exposes the same `Sink`/`Stream` surface, so the pipeline and forwarder below
        // are agnostic to which one runs.
        let (mixing_channel_tx, mix_rx) = hopr_transport_mixer::create(mixer_cfg);
        let transit_latency_cfg = self.cfg.transit_latency;
        processes.insert(
            HoprTransportProcess::MixerForwarder,
            hopr_utils::spawn_as_abortable!(async move {
                let mut mix_rx = mix_rx;
                let mut wire_sink = wire_msg_tx;

                if let Some(lat) = transit_latency_cfg {
                    // Concurrent transit-latency fan-out: spawn one short-lived task per
                    // packet so each packet ages through its own ~mean delay independently.
                    // A burst of N packets at mean=50 ms takes ~50 ms total, not N×50 ms.
                    //
                    // Without a tokio runtime the latency is silently skipped (pass-through).
                    #[cfg(feature = "runtime-tokio")]
                    {
                        let (tx, rx) = futures::channel::mpsc::unbounded();
                        let fan_out = async move {
                            while let Some(item) = futures::StreamExt::next(&mut mix_rx).await {
                                let mean_us = lat.mean.as_micros() as f64;
                                let std_us = lat.std_dev.as_micros() as f64;
                                let delay_us = if std_us > 0.0 {
                                    use rand_distr::{Distribution, Normal};
                                    Normal::new(mean_us, std_us)
                                        .expect("transit latency Normal params are valid")
                                        .sample(&mut rand::rng())
                                        .max(0.0_f64)
                                } else {
                                    mean_us.max(0.0)
                                };
                                let delay = Duration::from_micros(delay_us as u64);
                                let item_tx = tx.clone();
                                hopr_utils::runtime::prelude::spawn(async move {
                                    if !delay.is_zero() {
                                        futures_timer::Delay::new(delay).await;
                                    }
                                    let _ = item_tx.unbounded_send(item);
                                });
                            }
                            // `tx` drops here; the channel closes once all per-packet tasks send
                        };
                        let fan_in = async move {
                            let mut rx = rx;
                            while let Some(item) = futures::StreamExt::next(&mut rx).await {
                                if wire_sink.send(item).await.is_err() {
                                    tracing::error!(
                                        task = %HoprTransportProcess::MixerForwarder,
                                        "wire sink dropped — discarding transit-delayed packet"
                                    );
                                    break;
                                }
                            }
                        };
                        futures::join!(fan_out, fan_in);
                    }
                    #[cfg(not(feature = "runtime-tokio"))]
                    {
                        let _ = lat;
                        while let Some(item) = futures::StreamExt::next(&mut mix_rx).await {
                            if wire_sink.send(item).await.is_err() {
                                tracing::error!(
                                    task = %HoprTransportProcess::MixerForwarder,
                                    "wire sink dropped — discarding mixed packet"
                                );
                            }
                        }
                    }
                } else {
                    while let Some(item) = futures::StreamExt::next(&mut mix_rx).await {
                        if wire_sink.send(item).await.is_err() {
                            tracing::error!(
                                task = %HoprTransportProcess::MixerForwarder,
                                "wire sink dropped — discarding mixed packet"
                            );
                        }
                    }
                }

                tracing::warn!(
                    task = %HoprTransportProcess::MixerForwarder,
                    "long-running background task finished"
                );
            }),
        );

        // -- path cache background refresh (only when tokio runtime is available)
        #[cfg(feature = "runtime-tokio")]
        processes.insert(
            HoprTransportProcess::PathRefresh,
            hopr_utils::spawn_as_abortable!(self.path_planner.run_background_refresh()),
        );

        processes.insert(
            HoprTransportProcess::Medium,
            hopr_utils::spawn_as_abortable!(transport_layer_process().inspect(|_| tracing::warn!(
                task = %HoprTransportProcess::Medium,
                "long-running background task finished"
            ))),
        );

        let msg_protocol_bidirectional_channel_capacity =
            std::env::var("HOPR_INTERNAL_PROTOCOL_BIDIRECTIONAL_CHANNEL_CAPACITY")
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&c| c > 0)
                .unwrap_or(16_384);

        debug!(
            capacity = msg_protocol_bidirectional_channel_capacity,
            "creating protocol bidirectional channel"
        );
        let (tx_from_protocol, rx_from_protocol) = bounded_sink_channel::<
            trace_context::WithContext<(HoprPseudonym, ApplicationDataIn)>,
        >(msg_protocol_bidirectional_channel_capacity);
        let tx_from_protocol = trace_context::ContextSender::new(tx_from_protocol);

        // === START === cover traffic control
        // Allocate a cover traffic tag from the session telemetry partition to avoid
        // collisions with session and probing tags.
        let cover_traffic_allocated_tag = self
            .session_telemetry_tag_allocator
            .allocate()
            .ok_or_else(|| HoprTransportError::Api("failed to allocate cover traffic tag".into()))?;
        let cover_traffic_tag: Tag = cover_traffic_allocated_tag.value().into();

        // filter out the known cover traffic not to lose processing time with it
        // The allocated tag is moved into the closure to keep it alive for the transport lifetime.
        let rx_from_protocol = rx_from_protocol.filter_map(move |message| {
            let _keep_alive = &cover_traffic_allocated_tag;
            futures::future::ready((message.value.1.data.application_tag != cover_traffic_tag).then_some(message))
        });

        // prepare a cover traffic stream
        let cover_traffic_stream = CoverTrafficGeneration::build(&cover_traffic).filter_map(move |routing| {
            let start =
                hopr_api::types::crypto_random::random_integer(0, Some((RANDOM_DATA.len() - 100) as u64)) as usize;
            let data = &RANDOM_DATA[start..start + 100];

            futures::future::ready(if let Ok(data) = ApplicationData::new(cover_traffic_tag, data) {
                Some(trace_context::WithContext::new(
                    (routing, ApplicationDataOut::with_no_packet_info(data)),
                    tracing::debug_span!(parent: None, "cover_traffic"),
                ))
            } else {
                tracing::error!("failed to construct cover traffic packet");
                None
            })
        });

        // merge cover traffic with the two prioritized lanes: session data first, then probes, then
        // cover traffic as the last resort
        let merged_unresolved_output_data = output_priority::merge_lanes(
            unresolved_routing_msg_rx,
            probe_msg_rx,
            cover_traffic_stream,
            self.cfg.output_priority.probe_share,
        );

        // === END === cover traffic control

        // We have to resolve DestinationRouting -> ResolvedTransportRouting before
        // sending the external packets to the transport pipeline. Concurrency matches
        // the encoder stage (output_concurrency) to avoid head-of-line blocking on
        // cache-miss path lookups.
        let path_planner = self.path_planner.clone();
        let distress_threshold = self.cfg.packet.surb_store.distress_threshold;
        let routing_concurrency = {
            let avail = std::thread::available_parallelism()
                .ok()
                .map(|n| n.get())
                .unwrap_or(1)
                .max(1)
                * 8;
            self.cfg
                .packet
                .pipeline
                .output_concurrency
                .filter(|&n| n > 0)
                .unwrap_or(avail)
        };
        let all_resolved_external_msg_rx = crate::path::resolve::resolve_routing_stage_with_context(
            merged_unresolved_output_data,
            move |size_hint, max_surbs, unresolved| {
                let path_planner = path_planner.clone();
                async move { path_planner.resolve_routing(size_hint, max_surbs, unresolved).await }
            },
            self.path_planner.discarded_surbs_taker(),
            distress_threshold,
            routing_concurrency,
            crate::path::resolve::surb_resolution_wait(self.cfg.packet.pipeline.surb_resolution_wait),
        );

        let channels_dst = self
            .chain_api
            .domain_separators()
            .await
            .map_err(HoprTransportError::chain)?
            .channel;

        // The SSA generator is dimensioned from the global PIX config, and that is the only place
        // the dimensions come from: `new_session` reads them straight off this generator to build
        // what it announces, so every PIX Session on this node is established at exactly these
        // values and one generator suffices. `handle_ssa_request` (SessionManager) then holds the
        // Exit to them, rejecting a negotiated quota that differs before any client commitments are
        // generated. `new_exit_commitment` itself adds no range check — a `PixParams` can only
        // come from `try_new`, which is what bounds polys_per_ssa and shares_per_poly.
        //
        // Validated here rather than left to the constructor: `PixGlobalConfig` carries more than
        // the three fields `SsaGeneratorConfig` covers, and this used to be a SAFETY comment
        // asserting that it had already been validated "before this code runs" via
        // `#[validate(nested)]` — but nothing in this crate calls `validate()`, so the guarantee
        // rested entirely on every caller remembering to.
        validator::Validate::validate(&self.cfg.pix)
            .map_err(|error| HoprTransportError::Api(format!("invalid PIX configuration: {error}")))?;
        // Checked rather than `as`-cast: the validation above already bounds all three, but a
        // truncating cast would turn a future widening of any of those ranges into a silently
        // wrong-but-valid-looking dimension rather than a startup error.
        fn narrow<T: TryFrom<usize>>(value: usize, field: &str) -> errors::Result<T> {
            T::try_from(value).map_err(|_| HoprTransportError::Api(format!("PIX {field} out of range: {value}")))
        }
        // `try_new`, not `new`: the dimensions come from operator configuration, so a range
        // violation is a startup error to report rather than a panic to take down the node.
        let ssa_generator = Arc::new(
            hopr_protocol_pix::SsaShareGenerator::<HoprPixSpec>::try_new(hopr_protocol_pix::SsaGeneratorConfig {
                polynomials_per_ssa: narrow(self.cfg.pix.num_ssa_parts, "num_ssa_parts")?,
                threshold: narrow(self.cfg.pix.ssa_part_size, "ssa_part_size")?,
                surplus_shares: narrow(self.cfg.pix.surplus_shares(), "additional_shares")?,
            })
            .map_err(|error| HoprTransportError::Api(format!("invalid SSA generator configuration: {error}")))?,
        );

        let surb_round_trips = self.surb_round_trips.clone();

        let mut pipeline_builder = HoprPacketPipelineBuilder::new()
            .identity((&self.chain_key, &self.packet_key))
            .transport((mixing_channel_tx, wire_msg_rx))
            .api((tx_from_protocol, all_resolved_external_msg_rx))
            .surb_store(self.path_planner.surb_store.clone())
            .chain_api(self.chain_api.clone())
            .ticket_factory(ticket_factory)
            .ssa_generator(ssa_generator.clone())
            .channels_dst(channels_dst)
            .with_counters(self.counters.clone())
            .with_surb_telemetry(
                surb_round_trips.clone(),
                protocol::surb_telemetry::path_slots_of(self.graph.clone()),
            )
            .with_config(self.cfg.packet);
        if let Some(ledger) = unacked_value_ledger {
            pipeline_builder = pipeline_builder.unacked_value_ledger(ledger);
        }

        // ── PixToolbox for the SessionManager ────────────────────────────
        // The SessionManager needs a PixToolbox on all node types to handle
        // PIX protocol messages (SsaRequest on Entry, SsaCommit on Exit).
        // Only Exit nodes construct an SsaReconstructor and wire SSA recovery
        // events back through the packet pipeline. Relay nodes do NOT
        // participate in PIX share processing at the pipeline level.
        // Entry nodes get a bare-bones PixToolbox (share_generator + dummy
        // reconstructor) to handle SsaRequest, but do not use the
        // reconstructor for SSA recovery.
        let pix_toolbox = match (role, exit_ack_share) {
            (protocol::NodeType::Exit, Some(ref ssa_events)) => {
                let (pix_tools, pipeline_builder) = wire_exit_pix(
                    pipeline_builder,
                    ssa_generator.clone(),
                    ssa_reconstructor(&self.cfg.pix)?,
                    ssa_events,
                    self.smgr.clone(),
                    &mut processes,
                );

                let pipeline_processes = pipeline_builder.build_for_exit();
                processes.extend_from(pipeline_processes);
                Some(pix_tools)
            }
            (protocol::NodeType::Relay, None) => {
                // Pure relay nodes do not participate in PIX — do not create a
                // PixToolbox so the SessionManager rejects UsePIX
                // pre-emptively during session initiation.
                let pipeline_processes = pipeline_builder.with_ticket_events(ticket_events).build_for_relay();
                processes.extend_from(pipeline_processes);
                None
            }
            (protocol::NodeType::Relay, Some(ref ssa_events)) => {
                // A relay that also acts as an Exit (has exit_ack_share) needs
                // a full PixToolbox to handle the PIX handshake — the same wiring as the
                // `(Exit, Some)` arm above, differing only in the terminal below.
                let (pix_tools, pipeline_builder) = wire_exit_pix(
                    pipeline_builder,
                    ssa_generator.clone(),
                    ssa_reconstructor(&self.cfg.pix)?,
                    ssa_events,
                    self.smgr.clone(),
                    &mut processes,
                );

                let pipeline_processes = pipeline_builder.with_ticket_events(ticket_events).build_for_relay();
                processes.extend_from(pipeline_processes);
                Some(pix_tools)
            }
            (protocol::NodeType::Entry, Some(ref ssa_events)) => {
                // Entry nodes need a bare-bones PixToolbox (share_generator only)
                // to handle incoming SsaRequest messages from the Exit.
                // No SSA reconstruction needed on Entry — forward events to the
                // PIX event broadcast so subscribers (e.g. tests) see them.
                // Configured like any other, not left on the defaults: this reconstructor is called
                // "dummy" because Entry does not reconstruct, but it is not provably unreachable —
                // the comment below records that an inbound `UsePIX` does reach `handle_ssa_commit`
                // here. A knob that binds on some node roles and not others is the same defect
                // shape as a comment quoting a constant it does not reference.
                let dummy_reconstructor = ssa_reconstructor(&self.cfg.pix)?;
                let (pix_tools, session_pix_events) = PixToolbox::new(ssa_generator.clone(), dummy_reconstructor);
                processes.insert(
                    HoprTransportProcess::PixEvents,
                    hopr_utils::spawn_as_abortable!(
                        // The same mapping as the Exit and Relay arms, deliberately: `DepositNeeded`
                        // is not *expected* here, but it is reachable. `SessionManager` has no
                        // notion of node role and this one runs with a live toolbox — only the
                        // incoming-session notification is drained below — so an inbound
                        // `StartSession` carrying `UsePIX` is accepted and ends in
                        // `handle_ssa_commit` emitting it. Panicking would take the whole PIX event
                        // task with it, stranding this node's own outbound deposits.
                        session_pix_events
                            .map(session_pix_event_to_pix_event)
                            .map(Ok)
                            .forward(ssa_events.clone().sink_map_err(HoprTransportError::other))
                    ),
                );

                processes.extend_from(pipeline_builder.build_for_entry());
                Some(pix_tools)
            }
            (_, None) => {
                // Nodes without pix_events sink (no PIX configured at all)
                let pipeline_processes = match role {
                    protocol::NodeType::Relay => pipeline_builder.with_ticket_events(ticket_events).build_for_relay(),
                    protocol::NodeType::Exit => pipeline_builder.build_for_exit(),
                    protocol::NodeType::Entry => pipeline_builder.build_for_entry(),
                };
                processes.extend_from(pipeline_processes);
                None
            }
        };

        // ── Ssmgr startup ─────────────────────────────────────────────────
        // Entry nodes don't accept incoming sessions, relay/exit nodes do.
        let smgr_start_res = if role != protocol::NodeType::Entry {
            self.smgr.start(
                unresolved_routing_msg_tx.clone(),
                on_incoming_session.ok_or_else(|| {
                    HoprTransportError::Api("on_incoming_session channel is required for relay/exit nodes".into())
                })?,
                pix_toolbox,
                on_session_admission,
            )
        } else {
            // An Entry establishes Sessions rather than admitting them, so there is nothing to ask
            // about even if the caller installed a session server.
            self.smgr.start(
                unresolved_routing_msg_tx.clone(),
                futures::sink::drain(),
                pix_toolbox,
                None,
            )
        };

        smgr_start_res
            .map_err(|_| HoprTransportError::Api("failed to start session manager".into()))?
            .into_iter()
            .enumerate()
            .map(|(i, jh)| (HoprTransportProcess::SessionsManagement(i + 1), jh))
            .for_each(|(k, v)| {
                processes.insert(k, v);
            });
        // -- periodic counter flush
        let flush_counters = self.counters.clone();
        let flush_graph = self.graph.clone();
        let flush_me = *self.packet_key.public();
        let flush_interval = self.cfg.counter_flush_interval;
        processes.insert(
            HoprTransportProcess::CounterFlush,
            hopr_utils::spawn_as_abortable!(async move {
                use hopr_api::graph::traits::{EdgeObservableWrite, EdgeWeightType};

                // The grace sits inside the interval, so consecutive reports stay one interval apart.
                let ack_grace = counter_flush_ack_grace(flush_interval);
                let mut ticks = futures_time::stream::interval(futures_time::time::Duration::from(flush_interval));
                while ticks.next().await.is_some() {
                    for (peer, num_packets, num_acks) in flush_counters.drain_settled(ack_grace).await {
                        tracing::trace!(
                            %peer,
                            num_packets,
                            num_acks,
                            "flushing protocol conformance counters"
                        );
                        flush_graph.upsert_edge(&flush_me, &peer, |obs| {
                            obs.record(EdgeWeightType::ImmediateProtocolConformance { num_packets, num_acks });
                        });
                    }
                }
            }),
        );

        // -- periodic SURB round-trip flush
        tracing::info!(?role, "starting surb round-trip flush task");
        let surb_flush_graph = self.graph.clone();
        let surb_flush_interval = self.cfg.surb_flush_interval;
        let surb_flush_smgr = self.smgr.clone();
        let surb_flush_planner = self.path_planner.clone();
        #[cfg(feature = "telemetry")]
        let surb_flush_store = self.path_planner.surb_store.clone();
        let latency_race_memory = self.cfg.latency_race_memory;
        let relayer_health_weight = self.cfg.relayer_health_weight;
        #[cfg(all(feature = "telemetry", not(test)))]
        lazy_static::initialize(&METRIC_SURB_GENERATION_BUMPS);
        #[cfg(all(feature = "telemetry", not(test)))]
        lazy_static::initialize(&METRIC_SURB_PENDING_LOST);
        processes.insert(
            HoprTransportProcess::SurbFlush,
            hopr_utils::spawn_as_abortable!(async move {
                let mut ticks = futures_time::stream::interval(futures_time::time::Duration::from(surb_flush_interval));
                let mut invalid = std::collections::HashMap::new();
                while ticks.next().await.is_some() {
                    let now_ms = hopr_utils::platform::time::native::current_time()
                        .as_unix_timestamp()
                        .as_millis();
                    // Records the pending map could not hold are lost silently as far as every other
                    // counter is concerned; reporting what was lost since the last tick is what makes
                    // the loss visible.
                    #[cfg(all(feature = "telemetry", not(test)))]
                    METRIC_SURB_PENDING_LOST.increment_by(surb_round_trips.take_pending_lost());
                    // Drops the records outlived by their horizon, a part of the map per tick.
                    surb_round_trips.expire_step();
                    // Refresh the SURB-store gauge alongside the flush tick. The store updates its
                    // accounting synchronously, but nothing on the hot path samples it, so without a
                    // poller the series would be declared and never emitted. Once per flush interval
                    // is ample for a ceiling reading, and the walk is read-only.
                    #[cfg(feature = "telemetry")]
                    surb_flush_store.surbs_held();

                    protocol::surb_telemetry::flush_into(&surb_round_trips, &surb_flush_graph, now_ms);
                    // Relayer health lives in the graph, so path selection prunes the dead and weights
                    // the stalled natively.
                    let reached = protocol::surb_telemetry::refresh_relayer_health(
                        &surb_round_trips,
                        &surb_flush_graph,
                        latency_race_memory,
                        relayer_health_weight,
                        || surb_flush_planner.refresh_cached_paths(),
                    )
                    .await;

                    // The counterparty sees only the first hop of the SURBs it holds, so it cannot tell
                    // which of them run through the dead relayer, and a FIFO store would spend them into
                    // the void until it turned over. Advancing the session's SURB generation makes it
                    // drop its whole stock on the next push. The write-off above is count-only (the SURBs
                    // through the relayer); the session's balancer is told the stock is gone instead, so
                    // that it refills from empty over the re-planned paths, at a pace (see
                    // `REFILL_PACING_SECS`) the paths can carry. The session is asked first: a session
                    // the manager no longer knows is only forgotten, its generation is not advanced
                    // (that would leave a stray entry in the store and log a bump for a closed session).
                    for pseudonym in reached {
                        if !surb_flush_smgr.on_counterparty_surbs_wiped(&pseudonym) {
                            surb_round_trips.forget_session(&pseudonym);
                            continue;
                        }
                        let generation = surb_flush_planner.surb_store.bump_generation(&pseudonym);
                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_SURB_GENERATION_BUMPS.increment();
                        tracing::info!(
                            %pseudonym,
                            generation,
                            "dead relayer verdict: SURB generation advanced, the counterparty drops its stock on the next push"
                        );
                    }

                    // The counterparty still counts SURBs through a dead relayer, so each session is
                    // told how many of those it holds, to replace them. Walks the pending map, so it
                    // runs off the runtime worker like the write-off above, and only while some
                    // session has SURBs written off: with none there is nothing to count, and the
                    // empty figure clears the marks left from before. A full pool refuses the walk
                    // before it runs; the marks are then kept as they are until the next tick, since an
                    // empty figure would clear every session's mark only to set it again.
                    let current = if surb_round_trips.has_write_offs() {
                        let registry = surb_round_trips.clone();
                        match hopr_utils::parallelize::cpu::spawn_blocking(move || registry.invalid(), "surb_invalid")
                            .await
                        {
                            Ok(current) => current,
                            Err(error) => {
                                tracing::warn!(%error, "invalid SURB update deferred to the next flush");
                                continue;
                            }
                        }
                    } else {
                        std::collections::HashMap::new()
                    };
                    for (session, (count, share)) in protocol::surb_telemetry::invalid_updates(&invalid, &current) {
                        if !surb_flush_smgr.set_invalid_surbs(&session, count, share) {
                            surb_round_trips.forget_session(&session);
                        } else if !invalid.contains_key(&session) {
                            tracing::info!(%session, count, share, "marking SURBs that cannot bring a reply home invalid");
                        } else if share == 0.0 {
                            tracing::info!(%session, "clearing invalid SURBs");
                        }
                    }
                    invalid = current;
                }
            }),
        );

        // -- network probing
        let manual_ping_channel_capacity = std::env::var("HOPR_INTERNAL_MANUAL_PING_CHANNEL_CAPACITY")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&c| c > 0)
            .unwrap_or(128);
        debug!(capacity = manual_ping_channel_capacity, "Creating manual ping channel");
        let (manual_ping_tx, manual_ping_rx_raw) =
            crossfire::mpsc::bounded_async::<ManualProbeRequest>(manual_ping_channel_capacity);
        let manual_ping_rx = manual_ping_rx_raw.into_stream();

        // -- ack silence detector (shadow mode: logs and counts, acts on nothing)
        if self.cfg.return_relayer_silence.enabled {
            let silence_cfg = self.cfg.return_relayer_silence;
            let silence_counters = self.counters.clone();
            #[cfg(all(feature = "telemetry", not(test)))]
            {
                lazy_static::initialize(&METRIC_ACK_SILENCE_VERDICTS);
                lazy_static::initialize(&METRIC_ACK_SILENT_PEERS);
            }
            processes.insert(
                HoprTransportProcess::AckSilence,
                hopr_utils::spawn_as_abortable!(async move {
                    use protocol::ack_silence::AckSilenceJudge;

                    let mut judge = AckSilenceJudge::new(silence_cfg);
                    let mut ticks =
                        futures_time::stream::interval(futures_time::time::Duration::from(silence_cfg.tick));
                    while ticks.next().await.is_some() {
                        let now = std::time::Instant::now();
                        let events = judge.observe(now, silence_counters.totals_snapshot());
                        for event in events {
                            #[cfg(all(feature = "telemetry", not(test)))]
                            if matches!(event, protocol::ack_silence::AckSilenceEvent::BecameSilent { .. }) {
                                METRIC_ACK_SILENCE_VERDICTS.increment();
                            }
                            protocol::ack_silence::log_event(&event, false);
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_ACK_SILENT_PEERS.set(judge.silent_count() as f64);
                    }
                }),
            );
        }

        let probe =
            Probe::new(self.cfg.probe, self.probing_tag_allocator.clone()).with_control(self.probe_control.clone());

        let (probing_processes, probe_classifier) = probe
            .continuously_scan(
                probe_msg_tx.clone(),
                manual_ping_rx,
                RelayingProbes {
                    inner: cover_traffic,
                    allow_loopback: role == protocol::NodeType::Relay,
                },
                self.graph.clone(),
            )
            .await;

        processes.flat_map_extend_from(probing_processes, HoprTransportProcess::Probing);

        // manual ping
        self.ping
            .clone()
            .set(Pinger::new(
                PingConfig {
                    timeout: self.cfg.probe.timeout,
                },
                manual_ping_tx,
            ))
            .map_err(|_| HoprTransportError::Api("must set the ticket aggregation writer only once".into()))?;

        let surb_anomaly_ticks = futures_time::stream::interval(futures_time::time::Duration::from(
            self.cfg.surb_collapse_recheck_interval,
        ))
        .map(|_| ());
        #[cfg(all(feature = "telemetry", not(test)))]
        lazy_static::initialize(&METRIC_SURB_RECOVERY_LOOPBACKS);
        processes.insert(
            HoprTransportProcess::SurbRecoveryProbe,
            hopr_utils::spawn_as_abortable!(watch_recovery_triggers(
                *self.packet_key.public(),
                self.graph.clone(),
                self.ping.get().expect("just set above").clone(),
                recovered_peers_rx,
                surb_anomaly_ticks,
            )),
        );

        // Wire incoming: cover-traffic-filtered stream → probe classify → (session dispatch).
        // This stage must run in a background task, so the pipeline drains even when the
        // caller discards the returned HoprSocket (e.g. edge-node builder).
        //
        // The channel uses a resilient for_each rather than .forward() so that a disconnected
        // receiver (HoprSocket dropped without consuming) logs an error and continues rather
        // than collapsing the entire ingress pipeline. Callers should use HoprSocket::reader()
        // and actively drain the stream; see hopr-lib builder for the reference drain.
        let (on_incoming_data_tx, on_incoming_data_rx) =
            bounded_sink_channel::<ApplicationDataIn>(msg_protocol_bidirectional_channel_capacity);
        let smgr = self.smgr.clone();
        let unresolved_routing_msg_tx_for_task = unresolved_routing_msg_tx.clone();
        processes.insert(
            HoprTransportProcess::SessionsManagement(0),
            hopr_utils::spawn_as_abortable!(async move {
                dispatch_incoming_messages(
                    rx_from_protocol,
                    probe_classifier,
                    unresolved_routing_msg_tx_for_task,
                    smgr,
                    on_incoming_data_tx,
                )
                .await;
                tracing::warn!(
                    task = %HoprTransportProcess::SessionsManagement(0),
                    "long-running background task finished"
                );
            }),
        );

        // Populate the OnceLock at the end, making sure everything before didn't fail.
        self.network
            .clone()
            .set(transport_network)
            .map_err(|_| HoprTransportError::Api("transport network viewer already set".into()))?;

        Ok((
            (on_incoming_data_rx.boxed(), unresolved_routing_msg_tx).into(),
            processes,
        ))
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn ping(
        &self,
        peer: &OffchainPublicKey,
    ) -> errors::Result<(std::time::Duration, <Graph as NetworkGraphView>::Observed)> {
        let me: &OffchainPublicKey = self.packet_key.public();
        if peer == me {
            return Err(HoprTransportError::Api("ping to self does not make sense".into()));
        }

        let pinger = self
            .ping
            .get()
            .ok_or_else(|| HoprTransportError::Api("ping processing is not yet initialized".into()))?;

        let latency = (*pinger).ping(peer).await?;

        if let Some(observations) = self.graph.edge(me, peer) {
            Ok((latency, observations))
        } else {
            Err(HoprTransportError::Api(format!(
                "no observations available for peer {peer}",
            )))
        }
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn new_session(
        &self,
        destination: Address,
        target: SessionTarget,
        cfg: SessionClientConfig,
    ) -> errors::Result<(HoprSession, HoprSessionConfigurator)> {
        let session = self.smgr.new_session(destination, target, cfg).await?;
        let id = *session.id();
        let instance = session.slot_instance();
        Ok((
            session,
            HoprSessionConfigurator {
                id,
                instance,
                smgr: Arc::downgrade(&self.smgr),
            },
        ))
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn listening_multiaddresses(&self) -> Vec<Multiaddr> {
        self.network
            .get()
            .ok_or_else(|| HoprTransportError::Api("transport network is not yet initialized".into()))
            .map(|network| network.listening_as().into_iter().collect())
            .unwrap_or_default()
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub fn announceable_multiaddresses(&self) -> Vec<Multiaddr> {
        let mut mas = self
            .local_multiaddresses()
            .into_iter()
            .filter(|ma| {
                crate::multiaddrs::is_supported(ma)
                    && (self.cfg.transport.announce_local_addresses || is_public_address(ma))
            })
            .map(|ma| strip_p2p_protocol(&ma))
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>();

        mas.sort_by(|l, r| {
            let is_left_dns = crate::multiaddrs::is_dns(l);
            let is_right_dns = crate::multiaddrs::is_dns(r);

            if !(is_left_dns ^ is_right_dns) {
                std::cmp::Ordering::Equal
            } else if is_left_dns {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });

        mas
    }

    /// Returns a reference to the network graph.
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    /// The handle that sets the rate of generated probes.
    ///
    /// A change reaches the running probe process on its next pull.
    pub fn probe_control(&self) -> ProbeControl {
        self.probe_control.clone()
    }

    /// Returns the per-relayer health, so connectivity events can report neighbours we lost or regained.
    pub fn relayer_health(&self) -> std::sync::Arc<protocol::surb_telemetry::RelayerHealth> {
        self.surb_round_trips.relayer_health()
    }

    /// Returns a reference to the SURB store.
    ///
    /// Exposed so that chain-level channel events can invalidate stored SURBs whose return path
    /// starts with a relayer this node can no longer pay.
    pub fn surb_store(&self) -> &MemorySurbStore {
        &self.path_planner.surb_store
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub fn local_multiaddresses(&self) -> Vec<Multiaddr> {
        self.network
            .get()
            .map(|network| network.listening_as().into_iter().collect())
            .unwrap_or_else(|| {
                tracing::error!("transport network is not yet initialized, cannot fetch announced multiaddresses");
                self.my_multiaddresses.clone()
            })
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn network_observed_multiaddresses(&self, peer: &OffchainPublicKey) -> Vec<Multiaddr> {
        match self
            .network
            .get()
            .ok_or_else(|| HoprTransportError::Api("transport network is not yet initialized".into()))
        {
            Ok(network) => match peer_id_mapper().map_key_to_id(peer) {
                Some(peer_id) => network
                    .multiaddress_of(&peer_id)
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                None => {
                    tracing::warn!(%peer, "no peer id for the packet key, cannot fetch observed multiaddresses");
                    vec![]
                }
            },
            Err(error) => {
                tracing::error!(%error, "failed to get observed multiaddresses");
                return vec![];
            }
        }
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn network_health(&self) -> Health {
        self.network
            .get()
            .ok_or_else(|| HoprTransportError::Api("transport network is not yet initialized".into()))
            .map(|network| network.health())
            .unwrap_or(Health::Red)
    }

    pub async fn network_connected_peers(&self) -> errors::Result<Vec<OffchainPublicKey>> {
        Ok(futures::stream::iter(
            self.network
                .get()
                .ok_or_else(|| {
                    tracing::error!("transport network is not yet initialized");
                    HoprTransportError::Api("transport network is not yet initialized".into())
                })?
                .connected_peers(),
        )
        .filter_map(|peer_id| async move {
            match peer_id_to_public_key(&peer_id) {
                Ok(key) => Some(key),
                Err(error) => {
                    tracing::warn!(%peer_id, %error, "failed to convert PeerId to OffchainPublicKey");
                    None
                }
            }
        })
        .collect()
        .await)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    pub fn network_peer_observations(&self, peer: &OffchainPublicKey) -> Option<<Graph as NetworkGraphView>::Observed> {
        self.graph.edge(self.packet_key.public(), peer)
    }

    /// Get connected peers with quality higher than some value.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn all_network_peers(
        &self,
        minimum_score: f64,
    ) -> errors::Result<Vec<(OffchainPublicKey, <Graph as NetworkGraphView>::Observed)>> {
        let me = self.packet_key.public();
        Ok(self
            .network_connected_peers()
            .await?
            .into_iter()
            .filter_map(|peer| {
                let observation = self.graph.edge(me, &peer);
                if let Some(info) = observation {
                    // An unobserved edge has no score and cannot clear any threshold.
                    if info.score().is_some_and(|score| score >= minimum_score) {
                        Some((peer, info))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<_>>())
    }
}

/// Maps a fully recovered SSA into the downstream event that carries the recovered deposit
/// key to the withdrawal strategy.
pub(crate) fn recovered_ssa_to_pix_event(
    rec: &RecoveredSsa<SimplePseudonym, <HoprPixSpec as PixSpec>::AddressPrivateKey>,
) -> PixEvent {
    PixEvent::PrivateKeyRecovered(PixPrivateKeyRecovered::new(
        rec.pool,
        PixAddressId::new(rec.ssa_id.pseudonym(), rec.ssa_id.ssa_index()),
        PixDepositSecret(rec.ssa.secret().clone()),
    ))
}

/// How many PIX share resolutions may be dispatched into the [`SessionManager`] at once.
///
/// A dispatch can block: lifecycle events are delivered to a per-session supervisor over a bounded
/// channel, so a session whose supervisor is busy backpressures its sender. All sessions share this
/// one stream, so dispatching sequentially would let one such session hold up PIX progress — and
/// therefore the pipelined next-SSA request — for every other session on the node.
const PIX_EVENT_DISPATCH_CONCURRENCY: usize = 64;

/// Maps a [`HoprSessionOutPixEvent`] into the upper-layer [`PixEvent`] carrying the deposit
/// instruction for the funding strategy.
fn session_pix_event_to_pix_event(event: HoprSessionOutPixEvent) -> PixEvent {
    match event {
        HoprSessionOutPixEvent::ReadyToDeposit(AgreedSsaQuota {
            ssa_id,
            deposit_address,
            quota_per_ssa,
            deposit_data,
        }) => PixEvent::NewDepositAddress(PixNewDepositAddress::new(
            PixAddressId::new(ssa_id.pseudonym(), ssa_id.ssa_index()),
            deposit_address.into(),
            quota_per_ssa,
            // What the Exit attached to this SSA in its `SsaRequest`, rebuilt by the Session layer
            // from the message. Empty when the Exit's pool produced none — `PixDepositData::is_empty`
            // is what tells the two apart, so there is nothing to signal here. It names the
            // Session's deposit pool.
            deposit_data,
        )),
        HoprSessionOutPixEvent::DepositNeeded(
            AgreedSsaQuota {
                ssa_id,
                deposit_address,
                quota_per_ssa,
                deposit_data,
            },
            notifier,
        ) => PixEvent::DepositAddressReceived(PixDepositAddressReceived::new(
            PixAddressId::new(ssa_id.pseudonym(), ssa_id.ssa_index()),
            deposit_address.into(),
            quota_per_ssa,
            // This node's own data coming back to it: the pool produced it for this SSA before the
            // request went out, and gets it returned now that the address it pays for is known.
            deposit_data,
            // Not optional as of hopr-api 4.0.1: the Exit always has a channel to report the deposit
            // on, and every `DepositAddressReceived` this maps from carries one.
            notifier,
        )),
        // Straight through: `PixDepositDataRequest` is the pool's own request type, and the Session
        // layer neither adds to it nor reads the answers off the channel it carries.
        HoprSessionOutPixEvent::DepositDataRequest(request) => PixEvent::DepositDataRequest(request),
    }
}

/// Notifies the [`SessionManager`] about a single PIX share resolution and returns the
/// upper-layer [`PixEvent`] it produces, if any.
async fn dispatch_share_resolution(smgr: Arc<HoprSessionManager>, resolution: HoprShareResolution) -> Option<PixEvent> {
    match resolution {
        ShareResolution::RecoveredSsa(ssa_recovery_event) => {
            if let Err(error) = smgr
                .dispatch_pix_event(HoprSessionInPixEvent::SsaRecovered(ssa_recovery_event.ssa_id))
                .await
            {
                tracing::error!(%error, "failed to dispatch SSA recovery PIX event to the SessionManager");
            }
            Some(recovered_ssa_to_pix_event(&ssa_recovery_event))
        }
        ShareResolution::AlmostRecoveredSsa(ssa_id) => {
            if let Err(error) = smgr
                .dispatch_pix_event(HoprSessionInPixEvent::SsaAlmostRecovered(ssa_id))
                .await
            {
                tracing::error!(%error, %ssa_id, "failed to dispatch early SSA recovery event to the SessionManager");
            }
            None
        }
        ShareResolution::InvalidShares {
            peer,
            ssa_id,
            observed_total,
        } => {
            tracing::error!(
                %peer, %ssa_id, observed_total,
                "first RP relayer sent acknowledgement indicating invalid PIX share from Entry"
            );
            if let Err(error) = smgr
                .dispatch_pix_event(HoprSessionInPixEvent::UnverifiableShares {
                    ssa_id,
                    observed_total,
                    peer,
                })
                .await
            {
                tracing::error!(%error, %ssa_id, "failed to dispatch invalid share PIX event to the SessionManager");
            }
            None
        }
        // Feeds the supervisor's recovery deadlines and the egress gate's progress ceiling. A funded
        // Session that stops making progress stops being served, so dropping these outright would
        // stall a healthy Session rather than merely lose a statistic.
        ShareResolution::Progress(progress) => {
            tracing::trace!(
                ssa_id = %progress.ssa_id,
                useful_shares = progress.useful_shares,
                shares_seen = progress.shares_seen,
                target = progress.target_useful_shares,
                recovered_polynomials = progress.recovered_polynomials,
                "pix recovery progress"
            );
            if let Err(error) = smgr
                .dispatch_pix_event(HoprSessionInPixEvent::RecoveryProgress(progress))
                .await
            {
                tracing::trace!(%error, ssa_id = %progress.ssa_id, "recovery progress for an unsupervised session");
            }
            None
        }
    }
}

/// Builds the Exit-side SSA reconstructor from operator configuration.
///
/// The single place `PixReconstructorConfig` becomes an `SsaReconstructorConfig`, called once per
/// node role that needs a reconstructor. Both production sites used to take
/// `SsaReconstructorConfig::default()` instead, which left all seven of the Exit's dials — capacity,
/// lifetimes, the acknowledgement window — unreachable from a config file.
///
/// `try_new` rather than `new`, for the same reason the generator uses it at the one call site
/// above: these values now come from an operator, so an out-of-range one is a startup error to
/// report and not a panic to take the node down with. `run_inner` has already validated
/// `self.cfg.pix` — `reconstructor` is `#[validate(nested)]` — so in practice this reports what that
/// validation would have caught anyway; it stays fallible because nothing in the type system says
/// the two must be called in that order.
fn ssa_reconstructor(cfg: &PixGlobalConfig) -> errors::Result<Arc<hopr_protocol_pix::SsaReconstructor<HoprPixSpec>>> {
    hopr_protocol_pix::SsaReconstructor::<HoprPixSpec>::try_new(cfg.reconstructor.into())
        .map(Arc::new)
        .map_err(|error| HoprTransportError::Api(format!("invalid SSA reconstructor configuration: {error}")))
}

/// Turns the reconstructor's synchronous resolution wake-up into an asynchronous stream.
///
/// The one-slot channel carries only wake-ups, never resolutions. A full channel therefore means a
/// wake-up is already pending and can be safely coalesced; the resolutions themselves remain in the
/// reconstructor until this stream or the acknowledgement fallback atomically takes them.
fn commitment_resolution_stream(
    ssa_reconstructor: Arc<hopr_protocol_pix::SsaReconstructor<HoprPixSpec>>,
) -> impl futures::Stream<Item = HoprShareResolution> + Send + 'static {
    let (ready_tx, ready_rx) = bounded_sink_channel::<()>(1);
    let registered = ssa_reconstructor.set_ready_resolution_notifier(move || match ready_tx.try_send(()) {
        Ok(()) | Err(crossfire::TrySendError::Full(())) => {}
        Err(crossfire::TrySendError::Disconnected(())) => {
            tracing::error!("PIX commitment-resolution notification stream is disconnected");
        }
    });
    if !registered {
        tracing::error!("PIX reconstructor already has a commitment-resolution notification stream");
    }

    let ssa_reconstructor = Arc::downgrade(&ssa_reconstructor);
    ready_rx.flat_map(move |_| {
        futures::stream::iter(
            ssa_reconstructor
                .upgrade()
                .map(|reconstructor| reconstructor.take_ready_resolutions())
                .unwrap_or_default(),
        )
    })
}

/// Wires the Exit-side PIX machinery: [`PixToolbox`], the recovered-share channel and the
/// [`HoprTransportProcess::PixEvents`] task, returning the toolbox and the pipeline builder with
/// share processing attached.
///
/// Shared by the `(Exit, Some)` and `(Relay, Some)` arms of `run_inner`, which differ only in the
/// terminal `build_for_*` call and the relay's extra `with_ticket_events` step. Both need the exact
/// same wiring, and keeping it in one place is not cosmetic: the previous two copies had already
/// drifted, with the comment on the reconstructor config fixed in the Exit copy only.
///
/// The reconstructor arrives built, like the generator, so that [`ssa_reconstructor`] stays the one
/// place a config turns into one and this stays infallible.
///
/// The caller keeps the terminal, so this returns the builder rather than the built processes.
/// Only the `exit_ack_proc` and `ssa_events` type parameters change; the rest pass through
/// untouched, which is why none of them carry bounds here.
#[allow(clippy::type_complexity)]
fn wire_exit_pix<WIn, WOut, Chain, S, TFact, G, AppOut, AppIn, TEvt, PixEvt>(
    pipeline_builder: HoprPacketPipelineBuilder<WIn, WOut, Chain, S, TFact, G, AppOut, AppIn, TEvt>,
    ssa_generator: Arc<hopr_protocol_pix::SsaShareGenerator<HoprPixSpec>>,
    ssa_reconstructor: Arc<hopr_protocol_pix::SsaReconstructor<HoprPixSpec>>,
    ssa_events: &PixEvt,
    smgr: Arc<HoprSessionManager>,
    processes: &mut AbortableList<HoprTransportProcess>,
) -> (
    PixToolbox,
    HoprPacketPipelineBuilder<
        WIn,
        WOut,
        Chain,
        S,
        TFact,
        G,
        AppOut,
        AppIn,
        TEvt,
        Arc<hopr_protocol_pix::SsaReconstructor<HoprPixSpec>>,
        CrossfireSink<HoprShareResolution>,
    >,
)
where
    PixEvt: futures::Sink<PixEvent> + Clone + Unpin + Send + 'static,
    PixEvt::Error: std::error::Error + Clone + Sync + Send + 'static,
{
    let commitment_resolutions = commitment_resolution_stream(ssa_reconstructor.clone());
    let (pix_tools, session_pix_events) = PixToolbox::new(ssa_generator, ssa_reconstructor.clone());
    let (ssa_share_resolution_events_tx, ssa_share_resolution_events_rx) = bounded_sink_channel(1024);
    processes.insert(
        HoprTransportProcess::PixEvents,
        hopr_utils::spawn_as_abortable!(
            pix_event_stream(
                session_pix_events,
                ssa_share_resolution_events_rx.merge(commitment_resolutions),
                smgr,
            )
            .map(Ok)
            .forward(ssa_events.clone().sink_map_err(HoprTransportError::other))
        ),
    );

    (
        pix_tools,
        pipeline_builder.with_exit_ack_share_processing(ssa_reconstructor, ssa_share_resolution_events_tx),
    )
}

/// Builds the merged PIX event stream feeding the upper layer.
///
/// Combines the Session-originated deposit instructions with the share resolutions coming out of
/// the packet pipeline. Share resolutions are dispatched into the `SessionManager` concurrently
/// (see [`PIX_EVENT_DISPATCH_CONCURRENCY`]).
///
/// Concurrency does not require ordering guarantees here: events for one session converge on that
/// session's supervisor, which is a single-threaded state machine whose handlers are idempotent per
/// phase and whose counters are absolute rather than incremental. Of the events belonging to one
/// cycle exactly one advances it and the rest are recognised as stale, whatever order they arrive
/// in.
fn pix_event_stream(
    session_pix_events: impl futures::Stream<Item = HoprSessionOutPixEvent> + Send + 'static,
    ssa_share_resolutions: impl futures::Stream<Item = HoprShareResolution> + Send + 'static,
    smgr: Arc<HoprSessionManager>,
) -> impl futures::Stream<Item = PixEvent> + Send + 'static {
    session_pix_events.map(session_pix_event_to_pix_event).merge(
        ssa_share_resolutions
            .then_concurrent(
                move |resolution| dispatch_share_resolution(smgr.clone(), resolution),
                PIX_EVENT_DISPATCH_CONCURRENCY,
            )
            .filter_map(futures::future::ready),
    )
}

// ---------------------------------------------------------------------------
// NetworkView impl for HoprTransport — wraps OnceLock<Net> access
// ---------------------------------------------------------------------------

impl<Chain, Graph, Net> NetworkView for HoprTransport<Chain, Graph, Net>
where
    Net: NetworkView + Send + Sync + 'static,
{
    fn listening_as(&self) -> std::collections::HashSet<Multiaddr> {
        self.network.get().map(|n| n.listening_as()).unwrap_or_default()
    }

    fn multiaddress_of(&self, peer: &PeerId) -> Option<std::collections::HashSet<Multiaddr>> {
        self.network.get()?.multiaddress_of(peer)
    }

    fn discovered_peers(&self) -> std::collections::HashSet<PeerId> {
        self.network.get().map(|n| n.discovered_peers()).unwrap_or_default()
    }

    fn connected_peers(&self) -> std::collections::HashSet<PeerId> {
        self.network.get().map(|n| n.connected_peers()).unwrap_or_default()
    }

    fn is_connected(&self, peer: &PeerId) -> bool {
        self.network.get().map(|n| n.is_connected(peer)).unwrap_or(false)
    }

    fn health(&self) -> Health {
        self.network.get().map(|n| n.health()).unwrap_or(Health::Red)
    }

    fn subscribe_network_events(
        &self,
    ) -> impl futures::Stream<Item = hopr_api::network::NetworkEvent> + Send + 'static {
        match self.network.get() {
            Some(n) => futures::future::Either::Left(n.subscribe_network_events()),
            None => futures::future::Either::Right(futures::stream::empty()),
        }
    }
}

// ---------------------------------------------------------------------------
// TransportOperations impl for HoprTransport
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl<Chain, Graph, Net> hopr_api::node::TransportOperations for HoprTransport<Chain, Graph, Net>
where
    Chain: ChainReadChannelOperations
        + ChainReadAccountOperations
        + hopr_api::chain::ChainWriteTicketOperations
        + ChainKeyOperations
        + hopr_api::chain::ChainReadTicketOperations
        + ChainValues
        + Clone
        + Send
        + Sync
        + 'static,
    Graph: NetworkGraphView<NodeId = OffchainPublicKey>
        + NetworkGraphUpdate
        + hopr_api::graph::NetworkGraphWrite<NodeId = OffchainPublicKey>
        + hopr_api::graph::NetworkGraphTraverse<NodeId = OffchainPublicKey>
        + Clone
        + Send
        + Sync
        + 'static,
    <Graph as NetworkGraphView>::Observed: EdgeObservableRead + Send,
    <Graph as hopr_api::graph::NetworkGraphTraverse>::Observed: EdgeObservableRead + Send + 'static,
    <Graph as hopr_api::graph::NetworkGraphWrite>::Observed: hopr_api::graph::traits::EdgeObservableWrite + Send,
    Net: NetworkView + NetworkStreamControl + Clone + Send + Sync + 'static,
{
    type Error = errors::HoprTransportError;
    type Observable = <Graph as NetworkGraphView>::Observed;

    async fn ping(&self, key: &OffchainPublicKey) -> Result<(Duration, Self::Observable), Self::Error> {
        self.ping(key).await
    }

    async fn observed_multiaddresses(&self, key: &OffchainPublicKey) -> Vec<Multiaddr> {
        self.network_observed_multiaddresses(key).await
    }
}

/// Maximum application-layer payload that fits in a single HOPR sphinx packet (bytes).
pub const PACKET_PAYLOAD_SIZE: usize = hopr_crypto_packet::prelude::HoprPacket::PAYLOAD_SIZE;

#[cfg(test)]
mod pix_recovery_event_tests {
    use std::{sync::Arc, time::Duration};

    use futures::StreamExt;
    use hopr_api::{
        node::{PixAddressId, PixEvent},
        types::{
            crypto::{
                keypairs::{Keypair, OffchainKeypair},
                types::{HalfKey, SimplePseudonym},
            },
            crypto_random::{Randomizable, random_bytes},
            internal::prelude::VerifiedAcknowledgement,
        },
    };
    use hopr_crypto_packet::HoprPixSpec;
    use hopr_protocol_pix::{
        EntryShareGenerator, ExitAcknowledgementShareProcessor, PixSpec, ShareResolution, SsaGeneratorConfig, SsaId,
        SsaIndex, SsaReconstructor, SsaReconstructorConfig, SsaShareGenerator, TaggedEncryptedPartialSsaShare,
    };

    use super::{commitment_resolution_stream, recovered_ssa_to_pix_event};

    /// A commitment that redeems the final deferred acknowledgement must deliver the recovered key
    /// without waiting for another acknowledgement batch that may never arrive.
    #[test_log::test(tokio::test)]
    async fn commitment_recovery_reaches_the_private_key_event_without_a_later_ack() -> anyhow::Result<()> {
        let cfg = SsaGeneratorConfig {
            polynomials_per_ssa: 2,
            threshold: 2,
            surplus_shares: 0,
        };
        let generator = SsaShareGenerator::<HoprPixSpec>::new(cfg);
        let reconstructor = Arc::new(SsaReconstructor::<HoprPixSpec>::new(SsaReconstructorConfig {
            early_recovery_threshold: 1.0,
            ..Default::default()
        }));
        let mut commitment_resolutions = Box::pin(commitment_resolution_stream(reconstructor.clone()));

        let pseudonym = SimplePseudonym::random();
        let peer = OffchainKeypair::random();
        let ssa_id = SsaId::new(pseudonym, SsaIndex::MIN);

        let client = generator.new_ssa_commitment(&pseudonym, SsaIndex::MIN)?;
        let server_commitment = reconstructor.new_exit_commitment(
            ssa_id,
            hopr_protocol_pix::PixParams::try_new_for::<HoprPixSpec>(2, 2, 0)?,
        )?;
        let expected_addr = HoprPixSpec::group_to_deposit_address(client.ssa_commitment + server_commitment)
            .ok_or_else(|| anyhow::anyhow!("deposit address"))?;

        // Every share and acknowledgement arrives before the client commitment, so all of them
        // defer waiting for their verifier and this acknowledgement call returns no resolution.
        let mut acks = Vec::new();
        while let Some((msg, share)) = {
            let msg = random_bytes::<20>();
            generator.next_share(&pseudonym, &msg).map(|v| v.map(|u| (msg, u)))
        }? {
            let ack = HalfKey::random();
            let enc = share.share.encrypt(&share.id, &ack)?;
            reconstructor.insert_encrypted_share(
                peer.public(),
                ack.to_challenge()?,
                TaggedEncryptedPartialSsaShare::new(pseudonym, &msg, enc)?,
            )?;
            acks.push(VerifiedAcknowledgement::new(ack, &peer).leak());
        }

        assert!(
            reconstructor.acknowledge_shares(*peer.public(), acks)?.is_empty(),
            "acknowledgements must remain deferred until the commitment installs their verifiers"
        );

        // This is the final input. In particular, there is no acknowledge_shares call below to
        // pull a parked resolution out of the reconstructor.
        client.process_into_reconstructor(reconstructor.as_ref())?;

        let progress = tokio::time::timeout(Duration::from_secs(1), commitment_resolutions.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for commitment-side recovery progress"))?
            .ok_or_else(|| anyhow::anyhow!("commitment resolution stream ended before reporting progress"))?;
        assert!(matches!(progress, ShareResolution::Progress(_)));

        let recovered = tokio::time::timeout(Duration::from_secs(1), commitment_resolutions.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for commitment-side SSA recovery"))?
            .ok_or_else(|| anyhow::anyhow!("commitment resolution stream ended before SSA recovery"))?;
        let rec = recovered
            .try_as_recovered_ssa()
            .ok_or_else(|| anyhow::anyhow!("expected a RecoveredSsa resolution"))?;

        // The wake-up is coalesced and the buffer is atomically taken, so the same recovery cannot
        // be emitted a second time.
        assert!(futures::poll!(commitment_resolutions.next()).is_pending());

        assert_eq!(<HoprPixSpec as PixSpec>::DepositAddress::from(&rec.ssa), expected_addr);

        let PixEvent::PrivateKeyRecovered(pk) = recovered_ssa_to_pix_event(&rec) else {
            anyhow::bail!("expected PrivateKeyRecovered");
        };

        assert_eq!(pk.id, PixAddressId::new(&pseudonym, ssa_id.ssa_index()));
        assert_eq!(pk.secret.0.as_ref(), rec.ssa.secret().as_ref());

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    mod dispatch;
    #[cfg(feature = "testing")]
    mod entry_and_exit_role;

    pub(crate) mod support {
        //! Capture structured records and formatted ancestry using the same subscriber.
        //!
        //! Tests asserting routing event counts use `serial_test::serial(routing_logs)` to isolate
        //! subscriber registration and its process-wide callsite cache from other capture tests.

        use std::{collections::BTreeMap, io::Write, sync::Arc};

        use parking_lot::Mutex;
        use test_log::tracing_subscriber::{self as subscriber, Layer, layer::SubscriberExt, registry::LookupSpan};
        use tracing::{Subscriber, field::Visit};

        #[derive(Default)]
        struct Fields(BTreeMap<String, String>);

        impl Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
        }

        pub(crate) struct Record {
            pub fields: BTreeMap<String, String>,
            pub ancestry: Vec<&'static str>,
        }

        #[derive(Clone, Default)]
        pub(crate) struct Logs {
            events: Arc<Mutex<Vec<Record>>>,
            output: Arc<Mutex<Vec<u8>>>,
            causes: Arc<Mutex<Vec<(&'static str, &'static str)>>>,
        }

        impl Logs {
            pub fn with_cpu_subscriber<F>(
                &self,
                subscriber: impl Subscriber + Send + Sync + 'static,
                future: F,
            ) -> anyhow::Result<F::Output>
            where
                F: std::future::Future + Send,
                F::Output: Send,
            {
                use tracing::instrument::WithSubscriber;

                let dispatch = tracing::Dispatch::new(subscriber);
                let worker_dispatch = dispatch.clone();
                // Keep the scoped dispatcher installed through utility task/span destruction, not just
                // the decoder callback. Production workers use the process-wide subscriber.
                let pool = hopr_utils::parallelize::cpu::rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .spawn_handler(move |thread| {
                        let dispatch = worker_dispatch.clone();
                        std::thread::Builder::new()
                            .spawn(move || tracing::dispatcher::with_default(&dispatch, || thread.run()))
                            .map(|_| ())
                    })
                    .build()?;
                let runtime = tokio::runtime::Handle::current();
                Ok(tokio::task::block_in_place(|| {
                    pool.install(|| runtime.block_on(future.with_subscriber(dispatch)))
                }))
            }

            pub fn subscriber(&self, level: tracing::Level) -> impl Subscriber + Send + Sync + 'static {
                self.subscriber_disabling_spans(level, &[])
            }

            pub fn subscriber_disabling_spans(
                &self,
                level: tracing::Level,
                disabled_spans: &'static [&'static str],
            ) -> impl Subscriber + Send + Sync + 'static {
                let output = self.output.clone();
                subscriber::registry()
                    .with(self.clone())
                    .with(
                        subscriber::fmt::layer()
                            .with_ansi(false)
                            .without_time()
                            .with_writer(move || Writer(output.clone())),
                    )
                    // Scoped test subscribers run concurrently with different filters. Check the active
                    // subscriber on each event rather than caching a callsite's interest at a fixed level.
                    .with(subscriber::filter::dynamic_filter_fn(move |metadata, _| {
                        *metadata.level() <= level && !(metadata.is_span() && disabled_spans.contains(&metadata.name()))
                    }))
            }

            pub fn records(&self, message: &str) -> Vec<Record> {
                self.events
                    .lock()
                    .iter()
                    .filter(|event| event.fields.get("message").is_some_and(|value| value == message))
                    .map(|event| Record {
                        fields: event.fields.clone(),
                        ancestry: event.ancestry.clone(),
                    })
                    .collect()
            }

            pub fn output(&self) -> String {
                String::from_utf8_lossy(&self.output.lock()).into_owned()
            }

            pub fn causes(&self) -> Vec<(&'static str, &'static str)> {
                self.causes.lock().clone()
            }
        }

        impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Logs {
            fn on_follows_from(
                &self,
                span: &tracing::span::Id,
                follows: &tracing::span::Id,
                ctx: subscriber::layer::Context<'_, S>,
            ) {
                if let (Some(span), Some(cause)) = (ctx.span(span), ctx.span(follows)) {
                    self.causes.lock().push((span.name(), cause.name()));
                }
            }

            fn on_event(&self, event: &tracing::Event<'_>, ctx: subscriber::layer::Context<'_, S>) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                let ancestry = ctx
                    .event_scope(event)
                    .map_or_else(Vec::new, |scope| scope.from_root().map(|span| span.name()).collect());
                self.events.lock().push(Record {
                    fields: fields.0,
                    ancestry,
                });
            }
        }

        struct Writer(Arc<Mutex<Vec<u8>>>);

        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
    }

    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::unset(None, Some(Duration::from_secs(1)), Some(Duration::from_secs(1)))]
    #[case::override_wins(Some("2500"), Some(Duration::from_secs(1)), Some(Duration::from_millis(2500)))]
    #[case::override_enables_a_disabled_period(Some("3000"), None, Some(Duration::from_secs(3)))]
    #[case::unparsable_falls_back(Some("soon"), Some(Duration::from_secs(1)), Some(Duration::from_secs(1)))]
    #[case::unparsable_keeps_disabled(Some(""), None, None)]
    fn the_degraded_notify_period_env_override_wins_when_it_parses(
        #[case] raw: Option<&str>,
        #[case] configured: Option<Duration>,
        #[case] expected: Option<Duration>,
    ) {
        assert_eq!(expected, surb_degraded_notify_period_override(raw, configured));
    }

    /// A share-less SURB inserted into the store reaches the target the observer was wired to, and the wiring does
    /// not keep that target alive.
    #[test]
    fn shareless_surbs_inserted_into_the_store_reach_the_session_manager() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};

        use anyhow::Context;
        use hopr_api::types::{crypto::crypto_traits::Randomizable, internal::prelude::HoprPseudonym};
        use hopr_crypto_packet::prelude::HoprSurb;

        use super::{MemorySurbStore, SurbStore, forward_shareless_surbs};

        #[derive(Default)]
        struct Target(AtomicU64);

        let store = MemorySurbStore::default();
        let target = Arc::new(Target::default());
        let pseudonym = HoprPseudonym::random();
        let surb = HoprSurb::try_from(vec![0u8; HoprSurb::SIZE].as_slice()).context("fixture SURB")?;

        assert!(forward_shareless_surbs(
            &store,
            &target,
            move |target, observed, count| {
                assert_eq!(*observed, pseudonym);
                target.0.fetch_add(count, Ordering::Relaxed);
            }
        ));
        assert_eq!(1, Arc::strong_count(&target), "the wiring holds the target weakly");

        store.insert_surbs(pseudonym, vec![([1u8; 8], surb.clone()), ([2u8; 8], surb.clone())]);
        assert_eq!(2, target.0.load(Ordering::Relaxed));

        // Once the target is gone, inserting is still fine.
        drop(target);
        store.insert_surbs(pseudonym, vec![([3u8; 8], surb)]);
        Ok(())
    }

    /// `advance_generation` starts a new SURB generation in the store, once per call.
    #[tokio::test]
    async fn surb_admission_advance_generation_bumps_the_stores_generation() -> anyhow::Result<()> {
        use hopr_api::types::{crypto::crypto_traits::Randomizable, internal::prelude::HoprPseudonym};
        use hopr_protocol_hopr::SurbStoreConfig;

        use super::{MemorySurbStore, StoreSurbAdmission, SurbAdmissionControl, SurbStore};

        let admission = StoreSurbAdmission {
            store: MemorySurbStore::new(SurbStoreConfig::default()),
            round_trips: Default::default(),
        };
        let pseudonym: super::SessionId = HoprPseudonym::random();
        let before = admission.store.current_generation(&pseudonym);

        admission.advance_generation(&pseudonym);
        assert_eq!(before.wrapping_add(1), admission.store.current_generation(&pseudonym));
        admission.advance_generation(&pseudonym);
        assert_eq!(before.wrapping_add(2), admission.store.current_generation(&pseudonym));
        Ok(())
    }

    /// The admission seam's `raise_target` must reach the store, and only for the admission it names.
    ///
    /// `StoreSurbAdmission` is pure delegation, so this pins the wiring the SessionManager relies on:
    /// a raised target widens the ring the token names, and a stale token (a successor Session's
    /// admission) leaves the resident ring at the size its own admission gave it.
    #[test]
    fn surb_admission_raise_target_delegates_to_the_store() -> anyhow::Result<()> {
        use anyhow::Context;
        use hopr_api::types::{crypto::crypto_traits::Randomizable, internal::prelude::HoprPseudonym};
        use hopr_protocol_hopr::SurbStoreConfig;

        use super::{MemorySurbStore, StoreSurbAdmission, SurbAdmissionControl};

        let admission = StoreSurbAdmission {
            store: MemorySurbStore::new(SurbStoreConfig::default()),
            round_trips: Default::default(),
        };
        let pseudonym: super::SessionId = HoprPseudonym::random();

        // The ping tier, then the main tier the client ramps to.
        let token = admission.admit(&pseudonym, 688);
        let ping_ceiling = admission
            .store
            .admitted_ring_ceiling(&pseudonym)
            .context("the admission must have installed a ring")?;
        assert_eq!(1_032, ping_ceiling, "fixture: 688 with 50% headroom");

        admission.raise_target(&pseudonym, token, 6_887);
        assert!(
            admission.store.admitted_ring_ceiling(&pseudonym).unwrap_or(0) > ping_ceiling,
            "a raise must widen the ring the token names"
        );

        // A successor's admission invalidates the predecessor's token; the raise must then be a no-op.
        let successor = admission.admit(&pseudonym, 64);
        let successor_ceiling = admission.store.admitted_ring_ceiling(&pseudonym).unwrap_or(0);
        admission.raise_target(&pseudonym, token, 9_999);
        assert_eq!(
            successor_ceiling,
            admission.store.admitted_ring_ceiling(&pseudonym).unwrap_or(0),
            "a stale token must not widen the successor's ring"
        );
        assert_ne!(token, successor);

        // And retiring through the seam still releases the admission the store minted.
        admission.retire(&pseudonym, successor);
        assert!(
            admission.store.admitted_ring_ceiling(&pseudonym).is_none(),
            "the retire must release the ring"
        );

        Ok(())
    }

    /// A Session that announces the largest target the transport allows is admitted a full-size ring.
    ///
    /// The Exit gives a Session that announced no target exactly that figure
    /// (`maximum_surb_buffer_size`, set from `surb_buffer_target_ceiling`), so this is the link that
    /// makes such a Session's ring `rb_capacity` and not the few dozen SURBs the balancer's fallback
    /// would give it: the ceiling is two thirds of the capacity, and the store's default headroom of
    /// 50 % takes it back up. Integer division can leave it a SURB short.
    ///
    /// It pins the store arithmetic only. It calls `surb_buffer_target_ceiling` itself, so it would not
    /// notice the transport ceasing to set `maximum_surb_buffer_size` from it: the session manager
    /// config is built inline in `HoprTransport::new`, which has no seam small enough to test here.
    #[rstest]
    #[case::the_smallest_allowed(1_024)]
    #[case::a_round_one(30_000)]
    #[case::the_default(hopr_protocol_hopr::SurbStoreConfig::default().rb_capacity)]
    #[test]
    fn announcing_the_target_ceiling_admits_a_ring_of_the_full_capacity(
        #[case] rb_capacity: usize,
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        use hopr_api::types::{crypto::crypto_traits::Randomizable, internal::prelude::HoprPseudonym};
        use hopr_protocol_hopr::SurbStoreConfig;

        use super::{MemorySurbStore, StoreSurbAdmission, SurbAdmissionControl, surb_buffer_target_ceiling};

        let admission = StoreSurbAdmission {
            store: MemorySurbStore::new(SurbStoreConfig {
                rb_capacity,
                ..Default::default()
            }),
            round_trips: Default::default(),
        };
        let pseudonym: super::SessionId = HoprPseudonym::random();

        admission.admit(&pseudonym, surb_buffer_target_ceiling(rb_capacity));
        let ring = admission
            .store
            .admitted_ring_ceiling(&pseudonym)
            .context("the admission must have installed a ring")?;

        assert!(
            ring <= rb_capacity && rb_capacity - ring <= 1,
            "a Session announcing the target ceiling must get the whole {rb_capacity}-SURB capacity (to within a SURB \
             of rounding), got a ring of {ring}"
        );
        Ok(())
    }
}
