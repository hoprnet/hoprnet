use std::sync::Arc;

use futures::{FutureExt, SinkExt, StreamExt};
use futures_concurrency::stream::StreamExt as _;
use hopr_api::{
    ct::{ProbeRouting, ProbingTrafficGeneration},
    graph::{EdgeTransportTelemetry, NetworkGraphError, NetworkGraphUpdate, NetworkGraphView},
    types::{
        crypto::types::OffchainPublicKey, crypto_random::Randomizable, internal::prelude::*,
        primitive::traits::AsUnixTimestamp,
    },
};
use hopr_protocol_app::{
    prelude::{ApplicationDataIn, ApplicationDataOut, OutgoingPacketInfo, ReservedTag},
    v1::Tag,
};
use hopr_transport_tag_allocator::{AllocatedTag, TagAllocator};
use hopr_utils::{
    platform::time::native::current_time,
    runtime::{
        AbortableList,
        prelude::{spawn, timeout_fut},
    },
};
use tracing::{Instrument, instrument::WithSubscriber};

use crate::{
    HoprProbeProcess,
    config::ProbeConfig,
    content::Message,
    control::{ProbeControl, paced},
    ping::{ManualProbeRequest, PingQueryReplier},
    types::{NeighborProbe, NeighborTelemetry, PathTelemetry},
};

/// Longest a pong waits for egress capacity before it is dropped. It matches the default probe timeout: a pong the
/// pinger has already given up on is no use.
const PONG_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Maximum number of pongs waiting for egress capacity node-wide; further pongs are dropped.
const MAX_PENDING_PONGS: usize = 64;

/// Cumulative count of pongs dropped because `MAX_PENDING_PONGS` (64) pongs were already pending.
pub static PONG_PENDING_LIMIT_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Returns the cumulative count of pongs dropped because too many pongs were pending.
#[inline]
pub fn pong_pending_limit_drop_count() -> usize {
    PONG_PENDING_LIMIT_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Cumulative count of pongs dropped because the egress lane stayed full for `PONG_SEND_TIMEOUT` (3 s).
pub static PONG_TIMEOUT_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Returns the cumulative count of pongs dropped because their send timed out.
#[inline]
pub fn pong_timeout_drop_count() -> usize {
    PONG_TIMEOUT_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Cumulative count of loopback probes (manual or background-generated) dropped because the
/// probing telemetry tag pool was exhausted. Unlike the `Return`-routing rejection (which already
/// logs at `error` level with a distinguishing reason) this drop previously had no signal at all
/// beyond a bare `warn!`; `Pinger::loopback` is fire-and-forget, so this counter is the only way a
/// caller or a metrics/debug consumer can tell it happened.
pub static LOOPBACK_TAG_POOL_EXHAUSTED_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Returns the cumulative count of loopback probes dropped because the tag pool was exhausted.
#[inline]
pub fn loopback_tag_pool_exhausted_drop_count() -> usize {
    LOOPBACK_TAG_POOL_EXHAUSTED_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Cumulative count of loopback probes (manual or background-generated) dropped because sending
/// them onto the probe lane failed. Same rationale as [`LOOPBACK_TAG_POOL_EXHAUSTED_DROPS`]: this
/// drop previously had no signal beyond a bare `error!`, and `Pinger::loopback`'s fire-and-forget
/// contract means this counter is the only way to observe it externally.
pub static LOOPBACK_SEND_FAILED_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Returns the cumulative count of loopback probes dropped because the probe-lane send failed.
#[inline]
pub fn loopback_send_failed_drop_count() -> usize {
    LOOPBACK_SEND_FAILED_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}

type CacheNeighborKey = (HoprPseudonym, NeighborProbe);
type CacheNeighborValue = (Box<NodeId>, std::time::Duration, Option<PingQueryReplier>);

/// A registered loopback probe awaiting either a reply or expiry.
///
/// Registered before its send call resolves, so a reply racing that resolution still finds it (see
/// `a_manual_loopback_registers_its_tag_before_the_send_call_resolves`). `confirmed` starts `false` and
/// only flips once the send itself completes: while it is `false`, an expiry means the send was still
/// pending (e.g. a full egress lane), not a real path timeout, and the eviction listener must not record
/// one for it. Confirming replaces this value outright (via `Cache::entry(..).and_compute_with`) rather
/// than mutating it in place, so an older, already-evicted generation never observes a later one's state.
#[derive(Clone)]
struct PathProbeEntry {
    telemetry: PathTelemetry,
    // Never read: held only so the tag is released back to the pool on drop.
    #[allow(dead_code)]
    allocated_tag: Arc<AllocatedTag>,
    confirmed: bool,
}

impl PathProbeEntry {
    fn pending(telemetry: PathTelemetry, allocated_tag: Arc<AllocatedTag>) -> Self {
        Self {
            telemetry,
            allocated_tag,
            confirmed: false,
        }
    }
}

/// Result of classifying one incoming message through the probe layer.
pub enum ProbeDispatch {
    /// The message was a probe message and has been consumed internally.
    Consumed,
    /// The message was not related to probing; caller should route it further.
    Passthrough(HoprPseudonym, ApplicationDataIn),
}

/// Shared state used to classify incoming messages as probe or non-probe.
///
/// Obtained from [`Probe::continuously_scan`]. Use [`filter_stream`](ProbeClassifierState::filter_stream)
/// to wrap an incoming stream so that probe messages are consumed internally and non-probe messages
/// are yielded to the caller.
#[derive(Clone)]
pub struct ProbeClassifierState<G> {
    active_neighbor_probes: moka::future::Cache<CacheNeighborKey, CacheNeighborValue>,
    active_path_probes: moka::future::Cache<Tag, PathProbeEntry>,
    network_graph: G,
    pending_pongs: Arc<tokio::sync::Semaphore>,
}

impl<G> ProbeClassifierState<G>
where
    G: NetworkGraphUpdate + Clone + Send + Sync + 'static,
{
    /// Sends a pong from a task of its own, because the caller is the node's single ingress dispatcher and
    /// must never wait for egress capacity.
    ///
    /// At most [`MAX_PENDING_PONGS`] pongs wait at a time. A pong beyond that, or one that still has no room
    /// after [`PONG_SEND_TIMEOUT`], is dropped: by then the ping's sender has given up on it.
    fn send_pong<T>(
        &self,
        mut push_to_network: T,
        pseudonym: HoprPseudonym,
        routing: DestinationRouting,
        data: ApplicationDataOut,
    ) where
        T: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Unpin + Send + 'static,
        T::Error: Send,
    {
        let Ok(permit) = self.pending_pongs.clone().try_acquire_owned() else {
            PONG_PENDING_LIMIT_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::debug!(%pseudonym, "dropped a pong: too many pongs pending");
            return;
        };
        spawn(
            async move {
                match timeout_fut(PONG_SEND_TIMEOUT, push_to_network.send((routing, data))).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => tracing::error!(%pseudonym, "failed to send back a pong"),
                    Err(_) => {
                        PONG_TIMEOUT_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::debug!(%pseudonym, "dropped a pong: the egress lane stayed full")
                    }
                }
                drop(permit);
            }
            // The pong carries the ping's context, and its logs go to the caller's subscriber.
            .in_current_span()
            .with_current_subscriber(),
        );
    }

    /// Classify one incoming `(pseudonym, data)` pair.
    ///
    /// The `push_to_network` sink is used to send pong replies when the message is a Ping.
    /// Returns `Consumed` if the message was a probe, or `Passthrough` for all other messages.
    pub async fn classify<T>(
        &self,
        push_to_network: T,
        pseudonym: HoprPseudonym,
        in_data: ApplicationDataIn,
    ) -> ProbeDispatch
    where
        T: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Unpin + Send + 'static,
        T::Error: Send,
    {
        let tag: Tag = in_data.data.application_tag;

        // Routed through the same `entry(..).and_compute_with` machinery the confirmation step
        // uses, not a plain `remove`: moka serializes concurrent `and_compute_with` calls on the
        // same key against each other, but a plain `remove` goes through a separate code path
        // that isn't excluded by that serialization. A plain `remove` here could still run
        // between confirmation's read and its commit, so confirmation would resurrect an entry
        // this call just removed.
        let removed = self
            .active_path_probes
            .entry(tag)
            .and_compute_with(|maybe_entry| async move {
                match maybe_entry {
                    Some(_) => moka::ops::compute::Op::Remove,
                    None => moka::ops::compute::Op::Nop,
                }
            })
            .await
            .into_entry()
            .map(moka::Entry::into_value);

        if let Some(entry) = removed {
            let span = tracing::trace_span!("loopback_probe_reply", %pseudonym, %tag);
            let _entered = span.enter();
            tracing::trace!(%tag, "loopback probe successfully received");
            self.network_graph
                .record_edge::<NeighborTelemetry, PathTelemetry>(hopr_api::graph::MeasurableEdge::Probe(Ok(
                    EdgeTransportTelemetry::Loopback(entry.telemetry),
                )));
        } else if tag == ReservedTag::Ping.into() {
            let message: anyhow::Result<Message> = in_data
                .data
                .try_into()
                .map_err(|e| anyhow::anyhow!("failed to convert data into message: {e}"));

            match message {
                Ok(message) => match message {
                    Message::Telemetry(_) => {
                        tracing::warn!(%pseudonym, "received telemetry on reserved ping tag, ignoring");
                    }
                    Message::Probe(NeighborProbe::Ping(ping)) => {
                        tracing::trace!(%pseudonym, nonce = const_hex::encode(ping), "received ping");
                        tracing::trace!(%pseudonym, nonce = const_hex::encode(ping), "wrapping a pong in the found SURB");

                        let message = Message::Probe(NeighborProbe::Pong(ping));
                        if let Ok(data) = message.try_into() {
                            let routing = DestinationRouting::Return(pseudonym.into());
                            let data = ApplicationDataOut::with_no_packet_info(data);
                            self.send_pong(push_to_network, pseudonym, routing, data);
                        } else {
                            tracing::error!(%pseudonym, "failed to convert pong message into data");
                        }
                    }
                    Message::Probe(NeighborProbe::Pong(pong)) => {
                        tracing::trace!(%pseudonym, nonce = const_hex::encode(pong), "received pong");
                        if let Some((peer, start, replier)) = self
                            .active_neighbor_probes
                            .remove(&(pseudonym, NeighborProbe::Ping(pong)))
                            .await
                        {
                            let span = tracing::trace_span!("neighbor_probe_reply", %peer, %pseudonym, nonce = const_hex::encode(pong));
                            let _entered = span.enter();
                            let latency = current_time().as_unix_timestamp().saturating_sub(start);

                            if let NodeId::Offchain(opk) = peer.as_ref() {
                                tracing::trace!(%pseudonym, nonce = const_hex::encode(pong), latency_ms = latency.as_millis(), "probe successful");
                                self.network_graph.record_edge::<NeighborTelemetry, PathTelemetry>(
                                    hopr_api::graph::MeasurableEdge::Probe(Ok(EdgeTransportTelemetry::Neighbor(
                                        NeighborTelemetry {
                                            peer: *opk,
                                            rtt: latency,
                                        },
                                    ))),
                                )
                            } else {
                                tracing::warn!(%pseudonym, nonce = const_hex::encode(pong), latency_ms = latency.as_millis(), "probe successful to non-offchain peer");
                            }

                            if let Some(replier) = replier {
                                replier.notify(Ok(latency));
                            }
                        } else {
                            tracing::trace!(%pseudonym, nonce = const_hex::encode(pong), possible_reasons = "[timeout, adversary]", "received pong for unknown probe");
                        }
                    }
                },
                Err(error) => tracing::error!(%pseudonym, %error, "cannot deserialize message"),
            }
        } else {
            return ProbeDispatch::Passthrough(pseudonym, in_data);
        }

        ProbeDispatch::Consumed
    }

    /// Wraps `stream` as an in-place filter: probe messages are handled internally (telemetry,
    /// pong replies via `push_to_network`), non-probe messages are yielded.
    pub fn filter_stream<T, S>(
        self,
        push_to_network: T,
        stream: S,
    ) -> impl futures::Stream<Item = (HoprPseudonym, ApplicationDataIn)>
    where
        T: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Clone + Unpin + Send + Sync + 'static,
        T::Error: Send,
        S: futures::Stream<Item = (HoprPseudonym, ApplicationDataIn)>,
    {
        use futures::StreamExt;
        stream.filter_map(move |(pseudonym, data)| {
            let state = self.clone();
            let push = push_to_network.clone();
            async move {
                match state.classify(push, pseudonym, data).await {
                    ProbeDispatch::Consumed => None,
                    ProbeDispatch::Passthrough(ps, d) => Some((ps, d)),
                }
            }
        })
    }
}

/// Probe functionality builder.
///
/// The builder holds information about this node's own addresses and the configuration for the probing process. It is
/// then used to construct the probing process itself.
pub struct Probe {
    /// Probe configuration.
    cfg: ProbeConfig,
    /// Tag allocator for probing telemetry tags.
    tag_allocator: Arc<dyn TagAllocator + Send + Sync>,
    /// Handle that sets the rate of generated probes while the process runs.
    control: ProbeControl,
}

impl Probe {
    pub fn new(cfg: ProbeConfig, tag_allocator: Arc<dyn TagAllocator + Send + Sync>) -> Self {
        Self {
            cfg,
            tag_allocator,
            control: ProbeControl::default(),
        }
    }

    /// Replaces the handle that sets the rate of generated probes.
    ///
    /// Use it to share one handle between the probe process and the code that owns the dial.
    pub fn with_control(mut self, control: ProbeControl) -> Self {
        self.control = control;
        self
    }

    /// The handle that sets the rate of generated probes while the process runs.
    pub fn control(&self) -> ProbeControl {
        self.control.clone()
    }

    /// The main function that assembles and starts the probing process.
    ///
    /// Returns the abortable list of background tasks (probe emission) and a
    /// [`ProbeClassifierState`] for inline classification of incoming messages.
    /// Use [`ProbeClassifierState::filter_stream`] to wrap the incoming stream.
    ///
    /// `api_out` is the probe lane and carries outgoing probes only. Pongs do not use it:
    /// [`ProbeClassifierState::classify`] sends a pong through the sink its caller passes, which is
    /// the session lane. A pong therefore never queues behind a probe burst, and the probe lane
    /// stays a probe burst of a known bound.
    pub async fn continuously_scan<T, V, Tr, G>(
        self,
        api_out: T,       // probe lane: outgoing probes only, pongs go through `classify`
        manual_events: V, // explicit requests from the API
        probing_traffic_generator: Tr,
        network_graph: G,
    ) -> (AbortableList<HoprProbeProcess>, ProbeClassifierState<G>)
    where
        T: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Clone + Send + Sync + Unpin + 'static,
        T::Error: Send,
        V: futures::Stream<Item = ManualProbeRequest> + Send + 'static,
        Tr: ProbingTrafficGeneration + Send + Sync + 'static,
        G: NetworkGraphView + NetworkGraphUpdate + Clone + Send + Sync + 'static,
    {
        let max_parallel_probes = self.cfg.max_parallel_probes;

        // The generator keeps no clock: the dial sets how often it is pulled. Manually injected
        // probes -- neighbor pings and loopbacks alike -- join after this gate, so they are never
        // delayed or stopped by it.
        let probing_routes = paced(probing_traffic_generator.build(), &self.control, self.cfg.pace);

        // Currently active probes
        let network_graph_internal_neighbor = network_graph.clone();
        let network_graph_internal_path = network_graph.clone();
        let timeout = self.cfg.timeout;
        let active_neighbor_probes: moka::future::Cache<CacheNeighborKey, CacheNeighborValue> =
            moka::future::Cache::builder()
                .time_to_live(timeout)
                .max_capacity(100_000)
                .async_eviction_listener(
                    move |k: Arc<CacheNeighborKey>,
                          v: CacheNeighborValue,
                          cause|
                          -> moka::notification::ListenerFuture {
                        if matches!(cause, moka::notification::RemovalCause::Expired) {
                            // If the eviction cause is expiration => record as a failed probe
                            let store = network_graph_internal_neighbor.clone();
                            let (peer, _start, notifier) = v;
                            let span = tracing::trace_span!("neighbor_probe_expiry", %peer, pseudonym = %k.0);
                            let _entered = span.enter();

                            tracing::trace!(%peer, pseudonym = %k.0, probe = %k.1, reason = "timeout", "neighbor probe failed");
                            if let Some(replier) = notifier {
                                if matches!(peer.as_ref(), NodeId::Offchain(_)) {
                                    replier.notify(Err(()));
                                } else {
                                    tracing::warn!(
                                        reason = "non-offchain peer",
                                        "cannot notify timeout for non-offchain peer"
                                    );
                                }
                            };

                            if let NodeId::Offchain(opk) = peer.as_ref() {
                                let opk: OffchainPublicKey = *opk;
                                store
                                    .record_edge::<NeighborTelemetry, PathTelemetry>(
                                        hopr_api::graph::MeasurableEdge::Probe(Err(
                                            NetworkGraphError::ProbeNeighborTimeout(Box::new(opk)),
                                        )),
                                    );
                                futures::FutureExt::boxed(futures::future::ready(()))

                            } else {
                                futures::FutureExt::boxed(futures::future::ready(()))
                            }
                        } else {
                            // If the eviction cause is not expiration, nothing needs to be done
                            futures::FutureExt::boxed(futures::future::ready(()))
                        }
                    },
                )
                .build();

        let active_path_probes: moka::future::Cache<Tag, PathProbeEntry> = moka::future::Cache::builder()
            .time_to_live(timeout)
            .max_capacity(100_000)
            .async_eviction_listener(
                move |tag: Arc<Tag>, entry: PathProbeEntry, cause| -> moka::notification::ListenerFuture {
                    if matches!(cause, moka::notification::RemovalCause::Expired) && entry.confirmed {
                        // If the eviction cause is expiration and the send was confirmed => record as a failed probe.
                        // An entry whose send never got confirmed is still pending (e.g. a full egress lane) or was
                        // already cleaned up by the failed-send path; either way it must not count as a path timeout.
                        let span = tracing::trace_span!("loopback_probe_expiry", %tag);
                        let _entered = span.enter();
                        let store = network_graph_internal_path.clone();

                        tracing::trace!(%tag, reason = "timeout", "loopback probe failed");

                        store.record_edge::<NeighborTelemetry, PathTelemetry>(hopr_api::graph::MeasurableEdge::Probe(
                            Err(NetworkGraphError::ProbeLoopbackTimeout(entry.telemetry)),
                        ));
                        futures::FutureExt::boxed(futures::future::ready(()))
                    } else {
                        futures::FutureExt::boxed(futures::future::ready(()))
                    }
                },
            )
            .build();

        let push_to_network = api_out.clone();

        let mut processes = AbortableList::default();

        // Both caches only sweep expired entries as a side effect of their own get/insert
        // traffic (`classify`, here) -- so without this, a probe an idle node never answers
        // (background or manually injected) can leave the graph's last verdict unchanged
        // indefinitely instead of crediting the timeout. Driving it on a timer instead
        // decouples timeout accounting from whether the node sees any other traffic.
        let maintenance_neighbor_probes = active_neighbor_probes.clone();
        let maintenance_path_probes = active_path_probes.clone();
        processes.insert(
            HoprProbeProcess::CacheMaintenance,
            hopr_utils::spawn_as_abortable_named!("probe_cache_maintenance", async move {
                let mut ticker = tokio::time::interval(timeout);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    maintenance_neighbor_probes.run_pending_tasks().await;
                    maintenance_path_probes.run_pending_tasks().await;
                }
            }),
        );

        // -- Emit probes --
        let direct_neighbors =
            probing_routes
                .map(|peer| (peer, None))
                .merge(manual_events.filter_map(|request| async move {
                    match request {
                        ManualProbeRequest::Neighbor(peer, notifier) => {
                            let routing = DestinationRouting::Forward {
                                destination: Box::new(peer.into()),
                                pseudonym: Some(HoprPseudonym::random()),
                                forward_options: RoutingOptions::Hops(0.try_into().expect("0 is a valid u8")),
                                return_options: Some(RoutingOptions::Hops(0.try_into().expect("0 is a valid u8"))),
                            };
                            Some((ProbeRouting::Neighbor(routing), Some(notifier)))
                        }
                        ManualProbeRequest::Loopback(routing, path_id) => {
                            Some((ProbeRouting::Looping((routing, path_id)), None))
                        }
                    }
                }));

        let tag_allocator = self.tag_allocator.clone();
        let classifier_neighbor_probes = active_neighbor_probes.clone();
        let classifier_path_probes = active_path_probes.clone();
        let emit_diag = hopr_utils::runtime::diagnostics::ConcurrentDiagnostics::new(
            "probe_emit_for_each_concurrent",
            module_path!(),
            file!(),
            line!(),
        );
        processes.insert(
            HoprProbeProcess::Emit,
            hopr_utils::spawn_as_abortable_named!("probe_emit", async move {
                // The generator owns the handles that steer and wake the stream built from it; dropping
                // it would leave that stream idle for good once it first runs out of probes.
                let _generator = probing_traffic_generator;

                direct_neighbors
                    .for_each_concurrent(max_parallel_probes, move |(peer, notifier)| {
                        let active_neighbor_probes = active_neighbor_probes.clone();
                        let active_path_probes = active_path_probes.clone();
                        let push_to_network = push_to_network.clone();
                        let tag_allocator = tag_allocator.clone();
                        let emit_diag = emit_diag.clone();

                        emit_diag.wrap(|| async move {
                            match peer {
                                ProbeRouting::Neighbor(DestinationRouting::Forward {
                                    destination,
                                    pseudonym,
                                    forward_options,
                                    return_options,
                                }) => {
                                    let nonce = NeighborProbe::random_nonce();

                                    let message = Message::Probe(nonce);

                                    if let Ok(data) = message.try_into() {
                                        let routing = DestinationRouting::Forward {
                                            destination: destination.clone(),
                                            pseudonym,
                                            forward_options,
                                            return_options,
                                        };
                                        // Neighbor probes are sent to a direct neighbor and returned via a zero-hop
                                        // return path: only 1 SURB is ever consumed. See hoprnet/hoprnet#7972.
                                        let data = ApplicationDataOut {
                                            data,
                                            packet_info: Some(OutgoingPacketInfo {
                                                max_surbs_in_packet: 1,
                                                ..Default::default()
                                            }),
                                            surb_refund: Default::default(),
                                        };
                                        let mut push_to_network = push_to_network.clone();

                                        if let Err(_error) = push_to_network.send((routing, data)).await {
                                            tracing::error!("failed to send out a ping");
                                        } else {
                                            active_neighbor_probes
                                                .insert(
                                                    (
                                                        pseudonym
                                                            .expect("the pseudonym must be present in Forward routing"),
                                                        nonce,
                                                    ),
                                                    (destination, current_time().as_unix_timestamp(), notifier),
                                                )
                                                .await;
                                        }
                                    } else {
                                        tracing::error!("failed to convert ping message into data");
                                    }
                                }
                                ProbeRouting::Neighbor(DestinationRouting::Return(_surb_matcher)) => tracing::error!(
                                    error = "logical error",
                                    "resolved transport routing is not forward"
                                ),
                                // A loopback's whole point is a self-routed loop: `Return` routing here is a
                                // caller bug, not a transient failure. Reject it the same way the `Neighbor`
                                // arm above rejects its own logical-error case -- emitting it anyway would
                                // send nothing, time out, and get recorded as a false-negative edge
                                // measurement (`ProbeLoopbackTimeout`) under the caller's `path_id`.
                                ProbeRouting::Looping((DestinationRouting::Return(_surb_matcher), _path_id)) => {
                                    tracing::error!(
                                        error = "logical error",
                                        "resolved transport routing for a loopback probe is not a self-loop"
                                    )
                                }
                                ProbeRouting::Looping((routing @ DestinationRouting::Forward { .. }, path_id)) => {
                                    let telemetry = PathTelemetry {
                                        id: hopr_api::types::crypto_random::random_bytes(),
                                        path: std::array::from_fn(|i| path_id[i / 8].to_le_bytes()[i % 8]),
                                        timestamp: std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .unwrap_or_default()
                                            .as_millis(),
                                    };
                                    let message = Message::Telemetry(telemetry);

                                    if let Some(allocated_tag) = tag_allocator.allocate() {
                                        let tag_value = allocated_tag.value();
                                        let tag: Tag = tag_value.into();

                                        if let Ok(packet) = hopr_protocol_app::prelude::ApplicationData::new(
                                            tag_value,
                                            message.to_bytes().as_ref(),
                                        ) {
                                            let mut push_to_network = push_to_network.clone();

                                            // Register before sending: `classify` runs on a different task and
                                            // can observe a reply before this task observes `send`'s own `Ok`.
                                            // Inserting only after `send(..).await` resolves leaves a window
                                            // where a reply to a probe that genuinely went out finds no entry,
                                            // and the belated insert then sits until it times out and gets
                                            // wrongly recorded as `ProbeLoopbackTimeout`.
                                            let probe_entry =
                                                PathProbeEntry::pending(telemetry, Arc::new(allocated_tag));
                                            active_path_probes.insert(tag, probe_entry.clone()).await;

                                            // Loopback telemetry probes are self-routed and never replied to via
                                            // SURB, so no SURBs should be bundled. See hoprnet/hoprnet#7972.
                                            if let Err(_error) = push_to_network
                                                .send((
                                                    routing,
                                                    ApplicationDataOut {
                                                        data: packet,
                                                        packet_info: Some(OutgoingPacketInfo {
                                                            max_surbs_in_packet: 0,
                                                            ..Default::default()
                                                        }),
                                                        surb_refund: Default::default(),
                                                    },
                                                ))
                                                .await
                                            {
                                                LOOPBACK_SEND_FAILED_DROPS
                                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                                tracing::error!("failed to send out a loopback probe");
                                                // The probe never went out, so leave no registration behind --
                                                // otherwise it sits until its TTL expires and gets wrongly
                                                // recorded as a timeout for a probe that was never sent.
                                                active_path_probes.remove(&tag).await;
                                            } else {
                                                // The send is confirmed: replace the pending registration with a
                                                // confirmed one so the reply-timeout window starts from here, not
                                                // from before the (possibly slow, lane-backpressured) send. This is
                                                // a compute, not a plain re-insert: if `classify` already consumed
                                                // the registration via a reply that raced this confirmation, the
                                                // entry is gone and must stay gone -- re-inserting it here would
                                                // resurrect an already-settled probe and risk a false timeout or a
                                                // double credit for it.
                                                active_path_probes
                                                    .entry(tag)
                                                    .and_compute_with(|maybe_entry| {
                                                        let telemetry = probe_entry.telemetry;
                                                        let allocated_tag = probe_entry.allocated_tag.clone();
                                                        async move {
                                                            if maybe_entry.is_some() {
                                                                moka::ops::compute::Op::Put(PathProbeEntry {
                                                                    telemetry,
                                                                    allocated_tag,
                                                                    confirmed: true,
                                                                })
                                                            } else {
                                                                moka::ops::compute::Op::Nop
                                                            }
                                                        }
                                                    })
                                                    .await;
                                            }
                                        } else {
                                            tracing::error!("failed to construct data for path telemetry")
                                        }
                                    } else {
                                        LOOPBACK_TAG_POOL_EXHAUSTED_DROPS
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        tracing::warn!("probing telemetry tag pool exhausted, skipping loopback probe");
                                    }
                                }
                            }
                        })
                    })
                    .inspect(|_| {
                        tracing::warn!(
                            task = "transport (probe - generate outgoing)",
                            "long-running background task finished"
                        )
                    })
                    .await;
            }),
        );

        let classifier = ProbeClassifierState {
            active_neighbor_probes: classifier_neighbor_probes,
            active_path_probes: classifier_path_probes,
            network_graph,
            pending_pongs: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PONGS)),
        };

        (processes, classifier)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::RwLock, time::Duration};

    use async_trait::async_trait;
    use futures::future::BoxFuture;
    use hopr_api::{
        graph::{
            EdgeLinkObservable, MeasurableEdge, NetworkGraphError,
            traits::{EdgeNetworkObservableRead, EdgeObservableRead, EdgeObservableWrite, EdgeProtocolObservable},
        },
        types::crypto::keypairs::{ChainKeypair, Keypair, OffchainKeypair},
    };
    use hopr_protocol_app::prelude::{ApplicationData, ReservedTag, Tag};

    use super::*;
    use crate::errors::ProbeError;

    lazy_static::lazy_static!(
        static ref OFFCHAIN_KEYPAIR: OffchainKeypair = OffchainKeypair::random();
        static ref ONCHAIN_KEYPAIR: ChainKeypair = ChainKeypair::random();
        static ref NEIGHBOURS: Vec<OffchainPublicKey> = vec![
            *OffchainKeypair::random().public(),
            *OffchainKeypair::random().public(),
            *OffchainKeypair::random().public(),
            *OffchainKeypair::random().public(),
        ];
    );

    /// Test stub implementation of Observable.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct TestEdgeTransportObservations;

    impl EdgeLinkObservable for TestEdgeTransportObservations {
        fn record(&mut self, _latency: std::result::Result<Duration, ()>) {}

        fn average_latency(&self) -> Option<Duration> {
            None
        }

        // A measured, perfect link — so the probe tests see the same edge they did before the
        // trait gained the presence distinction. `has_observations` derives from this.
        fn average_probe_rate(&self) -> Option<f64> {
            Some(1.0)
        }

        fn score(&self) -> Option<f64> {
            Some(1.0)
        }
    }

    impl EdgeNetworkObservableRead for TestEdgeTransportObservations {
        fn is_connected(&self) -> Option<bool> {
            Some(true)
        }
    }

    impl EdgeProtocolObservable for TestEdgeTransportObservations {
        fn balance(&self) -> Option<hopr_api::graph::traits::Balance> {
            None
        }
    }

    impl hopr_api::graph::EdgeImmediateProtocolObservable for TestEdgeTransportObservations {
        fn ack_rate(&self) -> Option<f64> {
            None
        }
    }

    #[derive(Debug, Clone, Copy, Default)]
    pub struct TestEdgeObservations;

    impl EdgeObservableWrite for TestEdgeObservations {
        fn record(&mut self, _measurement: hopr_api::graph::traits::EdgeWeightType) {}
    }

    impl EdgeObservableRead for TestEdgeObservations {
        type ImmediateMeasurement = TestEdgeTransportObservations;
        type IntermediateMeasurement = TestEdgeTransportObservations;

        fn last_update(&self) -> std::time::Duration {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
        }

        fn immediate_qos(&self) -> Option<&Self::ImmediateMeasurement> {
            None
        }

        fn intermediate_qos(&self) -> Option<&Self::IntermediateMeasurement> {
            None
        }

        fn score(&self) -> Option<f64> {
            Some(1.0)
        }
    }

    #[derive(Debug, Clone)]
    pub struct PeerStore {
        me: OffchainPublicKey,
        get_peers: Arc<RwLock<VecDeque<Vec<OffchainPublicKey>>>>,
        #[allow(clippy::type_complexity)]
        on_finished: Arc<RwLock<Vec<(OffchainPublicKey, crate::errors::Result<Duration>)>>>,
        loopback_timeouts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl NetworkGraphUpdate for PeerStore {
        /// Store neighbor successes and timeouts in the test harness, ignoring loopback measurements.
        fn record_edge<N, P>(&self, telemetry: MeasurableEdge<N, P>)
        where
            N: hopr_api::graph::MeasurablePeer + Send + Clone,
            P: hopr_api::graph::MeasurablePath + Send + Clone,
        {
            let mut on_finished = self.on_finished.write().unwrap();

            match telemetry {
                hopr_api::graph::MeasurableEdge::Probe(Ok(EdgeTransportTelemetry::Neighbor(neighbor_telemetry))) => {
                    let peer: OffchainPublicKey = *neighbor_telemetry.peer();
                    let duration = neighbor_telemetry.rtt();
                    on_finished.push((peer, Ok(duration)));
                }
                hopr_api::graph::MeasurableEdge::Probe(Err(NetworkGraphError::ProbeNeighborTimeout(peer))) => {
                    on_finished.push((
                        *peer.as_ref(),
                        Err(ProbeError::TrafficError(NetworkGraphError::ProbeNeighborTimeout(peer))),
                    ));
                }
                MeasurableEdge::Probe(Err(NetworkGraphError::ProbeLoopbackTimeout(_))) => {
                    self.loopback_timeouts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                MeasurableEdge::Probe(Ok(EdgeTransportTelemetry::Loopback(_))) => {}
                _ => panic!("unexpected telemetry type, unimplemented"),
            }
        }

        fn record_node<N>(&self, _node: N)
        where
            N: hopr_api::graph::MeasurableNode + Send + Clone,
        {
            unimplemented!()
        }

        fn set_ticket_face_value(&self, _ticket_face_value: hopr_api::graph::traits::Balance) {}
    }

    #[async_trait]
    impl NetworkGraphView for PeerStore {
        type NodeId = OffchainPublicKey;
        type Observed = TestEdgeObservations;

        fn identity(&self) -> &OffchainPublicKey {
            &self.me
        }

        fn ticket_face_value(&self) -> Option<hopr_api::graph::traits::Balance> {
            None
        }

        fn node_count(&self) -> usize {
            self.get_peers.read().unwrap().front().map_or(0, |v| v.len())
        }

        fn contains_node(&self, _key: &OffchainPublicKey) -> bool {
            false
        }

        /// Returns a stream of all known nodes in the network graph.
        fn nodes(&self) -> futures::stream::BoxStream<'static, OffchainPublicKey> {
            let mut get_peers = self.get_peers.write().unwrap();
            Box::pin(futures::stream::iter(get_peers.pop_front().unwrap_or_default()))
        }

        fn edge(&self, _src: &OffchainPublicKey, _dest: &OffchainPublicKey) -> Option<TestEdgeObservations> {
            Some(TestEdgeObservations)
        }

        /// Probing never identifies a path by slot, so nothing here depends on this mapping.
        fn path_slot(&self, _key: &OffchainPublicKey) -> Option<u64> {
            None
        }
    }

    type TestClassifier = ProbeClassifierState<PeerStore>;

    /// Capture producer spans and the span depth at which each log message is emitted.
    #[derive(Clone, Default)]
    struct ProbeLogs {
        spans: Arc<parking_lot::Mutex<Vec<&'static str>>>,
        messages: Arc<parking_lot::Mutex<Vec<(String, usize)>>>,
        depth: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct MessageVisitor(String);

    impl tracing::field::Visit for MessageVisitor {
        /// Extract the message field without coupling the assertion to logger formatting.
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl tracing::Subscriber for ProbeLogs {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            // Tokio's runtime instrumentation is enabled by workspace features; only probe
            // spans and events belong to the producer-context assertions below.
            metadata.target().starts_with("hopr_transport_probe")
        }

        fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut spans = self.spans.lock();
            spans.push(attrs.metadata().name());
            tracing::span::Id::from_u64(spans.len() as u64)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut message = MessageVisitor(String::new());
            event.record(&mut message);
            self.messages
                .lock()
                .push((message.0, self.depth.load(std::sync::atomic::Ordering::Relaxed)));
        }

        fn enter(&self, _: &tracing::span::Id) {
            self.depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn exit(&self, _: &tracing::span::Id) {
            self.depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    /// Ordinary packets create no probe span; matched replies log inside their producer span.
    fn probe_reply_logs_stay_in_the_producer_span() -> anyhow::Result<()> {
        let logs = ProbeLogs::default();
        tracing::subscriber::with_default(logs.clone(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let store = PeerStore {
                        me: *OFFCHAIN_KEYPAIR.public(),
                        get_peers: Arc::new(RwLock::new(VecDeque::new())),
                        on_finished: Arc::new(RwLock::new(Vec::new())),
                        loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    };
                    let classifier = ProbeClassifierState {
                        active_neighbor_probes: moka::future::Cache::new(1),
                        active_path_probes: moka::future::Cache::new(1),
                        network_graph: store.clone(),
                        pending_pongs: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PONGS)),
                    };
                    let pseudonym = HoprPseudonym::random();
                    let ordinary = ApplicationDataIn {
                        data: ApplicationData::new(Tag::MAX, b"ordinary")?,
                        packet_info: Default::default(),
                    };
                    assert!(matches!(
                        classifier.classify(futures::sink::drain(), pseudonym, ordinary).await,
                        ProbeDispatch::Passthrough(..)
                    ));
                    assert!(
                        logs.spans.lock().is_empty(),
                        "ordinary packets must not create probe spans: {:?}",
                        *logs.spans.lock()
                    );

                    let nonce = [7; NeighborProbe::NONCE_SIZE];
                    classifier
                        .active_neighbor_probes
                        .insert(
                            (pseudonym, NeighborProbe::Ping(nonce)),
                            (
                                Box::new(NodeId::Offchain(NEIGHBOURS[0])),
                                current_time().as_unix_timestamp(),
                                None,
                            ),
                        )
                        .await;
                    classifier
                        .classify(
                            futures::sink::drain(),
                            pseudonym,
                            ApplicationDataIn {
                                data: Message::Probe(NeighborProbe::Pong(nonce)).try_into()?,
                                packet_info: Default::default(),
                            },
                        )
                        .await;
                    assert_eq!(&*logs.spans.lock(), &["neighbor_probe_reply"]);
                    assert!(
                        logs.messages
                            .lock()
                            .iter()
                            .any(|(message, depth)| { message == "probe successful" && *depth == 1 })
                    );
                    assert_eq!(
                        store
                            .on_finished
                            .read()
                            .map_err(|_| anyhow::anyhow!("probe graph lock poisoned"))?
                            .len(),
                        1
                    );
                    anyhow::Ok(())
                })
        })
    }

    struct TestInterface {
        probe_classifier: TestClassifier,
        from_probing_to_network_rx: futures::channel::mpsc::Receiver<(DestinationRouting, ApplicationDataOut)>,
        from_probing_to_network_tx: futures::channel::mpsc::Sender<(DestinationRouting, ApplicationDataOut)>,
        manual_probe_tx: futures::channel::mpsc::Sender<ManualProbeRequest>,
    }

    /// Run probe producers and classifiers with bounded test channels.
    async fn test_with_probing<F, Fut>(cfg: ProbeConfig, store: PeerStore, test: F) -> anyhow::Result<()>
    where
        Fut: std::future::Future<Output = anyhow::Result<()>>,
        F: Fn(TestInterface) -> Fut + Send + Sync + 'static,
    {
        test_with_probing_control(cfg, ProbeControl::default(), store, test).await
    }

    async fn test_with_probing_control<F, Fut>(
        cfg: ProbeConfig,
        control: ProbeControl,
        store: PeerStore,
        test: F,
    ) -> anyhow::Result<()>
    where
        Fut: std::future::Future<Output = anyhow::Result<()>>,
        F: Fn(TestInterface) -> Fut + Send + Sync + 'static,
    {
        let tag_allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )
        .expect("tag allocators should be created");
        let probing_allocator = tag_allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .expect("probing allocator should exist");

        let probe = Probe::new(cfg, probing_allocator).with_control(control);

        let (from_probing_to_network_tx, from_probing_to_network_rx) =
            futures::channel::mpsc::channel::<(DestinationRouting, ApplicationDataOut)>(100);

        let (manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(100);

        let (jhs, probe_classifier) = probe
            .continuously_scan(
                from_probing_to_network_tx.clone(),
                manual_probe_rx,
                TestProbeStrategy::ImmediateNeighbor { store: store.clone() },
                store,
            )
            .await;

        let interface = TestInterface {
            probe_classifier,
            from_probing_to_network_rx,
            from_probing_to_network_tx,
            manual_probe_tx,
        };

        let result = test(interface).await;

        jhs.abort_all();

        result
    }

    const NO_PROBE_PASSES: f64 = 0.0;
    const ALL_PROBES_PASS: f64 = 1.0;

    /// Simulates the network: receives outgoing probe packets and feeds pong responses back
    /// through the classifier (mirroring what the remote peer + packet pipeline would do).
    fn concurrent_classify(
        delay: Option<std::time::Duration>,
        pass_rate: f64,
        classifier: TestClassifier,
        push_to_network: futures::channel::mpsc::Sender<(DestinationRouting, ApplicationDataOut)>,
    ) -> impl Fn((DestinationRouting, ApplicationDataOut)) -> BoxFuture<'static, ()> {
        debug_assert!(
            (NO_PROBE_PASSES..=ALL_PROBES_PASS).contains(&pass_rate),
            "Pass rate must be between {NO_PROBE_PASSES} and {ALL_PROBES_PASS}"
        );

        move |(path, data_out): (DestinationRouting, ApplicationDataOut)| -> BoxFuture<'static, ()> {
            let classifier = classifier.clone();
            let push_to_network = push_to_network.clone();

            Box::pin(async move {
                if let DestinationRouting::Forward { pseudonym, .. } = path {
                    let message: Message = data_out.data.try_into().expect("failed to convert data into message");
                    if let Message::Probe(NeighborProbe::Ping(ping)) = message {
                        let pong_message = Message::Probe(NeighborProbe::Pong(ping));

                        if let Some(delay) = delay {
                            tokio::time::sleep(delay).await;
                        }

                        if rand::random_range(NO_PROBE_PASSES..=ALL_PROBES_PASS) < pass_rate {
                            let pseudonym = pseudonym.expect("the pseudonym is always known from cache");
                            classifier
                                .classify(
                                    push_to_network,
                                    pseudonym,
                                    ApplicationDataIn {
                                        data: pong_message
                                            .try_into()
                                            .expect("failed to convert pong message into data"),
                                        packet_info: Default::default(),
                                    },
                                )
                                .await;
                        }
                    }
                };
            })
        }
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn probe_should_record_value_for_manual_neighbor_probe() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(5),
            interval: std::time::Duration::from_secs(0),
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let mut manual_probe_tx = iface.manual_probe_tx;
            let from_probing_to_network_rx = iface.from_probing_to_network_rx;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;
            let probe_classifier = iface.probe_classifier;

            let (tx, mut rx) = futures::channel::mpsc::channel::<std::result::Result<Duration, ()>>(128);
            manual_probe_tx
                .send(ManualProbeRequest::Neighbor(NEIGHBOURS[0], PingQueryReplier::new(tx)))
                .await?;

            let _jh: hopr_utils::runtime::prelude::JoinHandle<()> = tokio::spawn(async move {
                from_probing_to_network_rx
                    .for_each_concurrent(
                        cfg.max_parallel_probes + 1,
                        concurrent_classify(None, ALL_PROBES_PASS, probe_classifier, from_probing_to_network_tx),
                    )
                    .await;
            });

            let _duration = tokio::time::timeout(std::time::Duration::from_secs(1), rx.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("Probe did not return a result in time"))?
                .map_err(|_| anyhow::anyhow!("Probe failed"))?;

            Ok(())
        })
        .await
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn probe_should_record_failure_on_manual_fail() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(5),
            interval: std::time::Duration::from_secs(0),
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let mut manual_probe_tx = iface.manual_probe_tx;
            let from_probing_to_network_rx = iface.from_probing_to_network_rx;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;
            let probe_classifier = iface.probe_classifier;

            let (tx, mut rx) = futures::channel::mpsc::channel::<std::result::Result<Duration, ()>>(128);
            manual_probe_tx
                .send(ManualProbeRequest::Neighbor(NEIGHBOURS[0], PingQueryReplier::new(tx)))
                .await?;

            let _jh: hopr_utils::runtime::prelude::JoinHandle<()> = tokio::spawn(async move {
                from_probing_to_network_rx
                    .for_each_concurrent(
                        cfg.max_parallel_probes + 1,
                        concurrent_classify(None, NO_PROBE_PASSES, probe_classifier, from_probing_to_network_tx),
                    )
                    .await;
            });

            // Nothing else drives the cache's own get/insert traffic here, so without the
            // periodic maintenance task this never arrives -- moka only sweeps expired entries
            // as a side effect of other cache activity.
            let result = tokio::time::timeout(cfg.timeout * 10, rx.next())
                .await
                .context("the manual probe's failure must be credited even on an otherwise idle node")?
                .ok_or_else(|| anyhow::anyhow!("reply channel closed before a result arrived"))?;
            assert!(result.is_err(), "an unanswered probe must be recorded as a failure");

            Ok(())
        })
        .await
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn probe_should_record_results_of_successful_automatically_generated_probes() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(20),
            max_parallel_probes: NEIGHBOURS.len(),
            interval: std::time::Duration::from_secs(0),
            pace: std::time::Duration::ZERO,
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new({
                let mut neighbors = VecDeque::new();
                neighbors.push_back(NEIGHBOURS.clone());
                neighbors
            })),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store.clone(), move |iface: TestInterface| async move {
            let from_probing_to_network_rx = iface.from_probing_to_network_rx;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;
            let probe_classifier = iface.probe_classifier;

            let _jh: hopr_utils::runtime::prelude::JoinHandle<()> = tokio::spawn(async move {
                from_probing_to_network_rx
                    .for_each_concurrent(
                        cfg.max_parallel_probes + 1,
                        concurrent_classify(None, ALL_PROBES_PASS, probe_classifier, from_probing_to_network_tx),
                    )
                    .await;
            });

            // Wait for the full probe lifecycle: emit → network round trip → process.
            // Must exceed cfg.timeout (the cache TTL) to avoid probes being evicted
            // as timeouts before the pong response is processed.
            tokio::time::sleep(cfg.timeout * 3).await;

            Ok(())
        })
        .await?;

        assert_eq!(
            store
                .on_finished
                .read()
                .expect("should be lockable")
                .iter()
                .filter(|(_peer, result)| result.is_ok())
                .count(),
            NEIGHBOURS.len()
        );

        Ok(())
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn probe_should_record_results_of_timed_out_automatically_generated_probes() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(10),
            max_parallel_probes: NEIGHBOURS.len(),
            interval: std::time::Duration::from_secs(0),
            pace: std::time::Duration::ZERO,
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new({
                let mut neighbors = VecDeque::new();
                neighbors.push_back(NEIGHBOURS.clone());
                neighbors
            })),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let timeout = cfg.timeout * 2;

        test_with_probing(cfg, store.clone(), move |iface: TestInterface| async move {
            let from_probing_to_network_rx = iface.from_probing_to_network_rx;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;
            let probe_classifier = iface.probe_classifier;

            let _jh: hopr_utils::runtime::prelude::JoinHandle<()> = tokio::spawn(async move {
                from_probing_to_network_rx
                    .for_each_concurrent(
                        cfg.max_parallel_probes + 1,
                        concurrent_classify(
                            Some(timeout),
                            ALL_PROBES_PASS,
                            probe_classifier,
                            from_probing_to_network_tx,
                        ),
                    )
                    .await;
            });

            // wait for the probes to start and finish
            tokio::time::sleep(timeout * 2).await;

            Ok(())
        })
        .await?;

        assert_eq!(
            store
                .on_finished
                .read()
                .expect("should be lockable")
                .iter()
                .filter(|(_peer, result)| result.is_err())
                .count(),
            NEIGHBOURS.len()
        );

        Ok(())
    }

    fn paced_store() -> PeerStore {
        PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new({
                let mut neighbors = VecDeque::new();
                neighbors.push_back(NEIGHBOURS.clone());
                neighbors
            })),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn probe_should_space_generated_probes_by_the_pace_divided_by_the_dial() -> anyhow::Result<()> {
        use anyhow::Context;

        const PACE: Duration = Duration::from_secs(1);
        anyhow::ensure!(NEIGHBOURS.len() >= 4, "the test needs 4 generated probes");

        let cfg = ProbeConfig {
            pace: PACE,
            ..Default::default()
        };
        let control = ProbeControl::default();

        test_with_probing_control(cfg, control.clone(), paced_store(), move |iface: TestInterface| {
            let control = control.clone();
            async move {
                let mut rx = iface.from_probing_to_network_rx;
                let start = tokio::time::Instant::now();
                let mut next = async || -> anyhow::Result<Duration> {
                    rx.next().await.context("a probe is emitted")?;
                    Ok(start.elapsed())
                };

                let first = next().await?;
                let second = next().await?;
                control.set_dial(Some(crate::Dial::ULTRA));
                let third = next().await?;
                control.set_dial(Some(crate::Dial::LOW));
                let fourth = next().await?;

                anyhow::ensure!(first == Duration::ZERO, "the first probe is immediate, was {first:?}");
                anyhow::ensure!(second - first == PACE, "dial 1.0 gap was {:?}", second - first);
                anyhow::ensure!(third - second == PACE / 2, "dial 2.0 gap was {:?}", third - second);
                anyhow::ensure!(fourth - third == PACE * 10, "dial 0.1 gap was {:?}", fourth - third);
                Ok(())
            }
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn probe_should_emit_no_generated_probe_while_the_dial_is_off() -> anyhow::Result<()> {
        use anyhow::Context;

        let control = ProbeControl::default();
        control.set_dial(None);

        test_with_probing_control(ProbeConfig::default(), control.clone(), paced_store(), move |iface| {
            let control = control.clone();
            async move {
                let mut rx = iface.from_probing_to_network_rx;

                let held = tokio::time::timeout(Duration::from_secs(60), rx.next()).await;
                anyhow::ensure!(held.is_err(), "no probe may be emitted while the dial is off");

                control.set_dial(Some(crate::Dial::HIGH));
                tokio::time::timeout(Duration::from_secs(60), rx.next())
                    .await
                    .context("probing resumes once a dial is set")?
                    .context("a probe is emitted")?;
                Ok(())
            }
        })
        .await
    }

    #[tokio::test]
    async fn probe_should_reply_with_pong_when_receiving_ping() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(100),
            interval: std::time::Duration::from_secs(10),
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let probe_classifier = iface.probe_classifier;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;
            let mut from_probing_to_network_rx = iface.from_probing_to_network_rx;

            // Build a Ping message with the reserved Ping tag
            let ping = NeighborProbe::random_nonce();
            let ping_nonce = match ping {
                NeighborProbe::Ping(n) => n,
                _ => unreachable!(),
            };
            let ping_msg = Message::Probe(ping);
            let app_data: ApplicationData = ping_msg.try_into().context("converting ping to ApplicationData")?;

            // Classify the ping directly — the classifier sends the pong reply to push_to_network
            let result = probe_classifier
                .classify(
                    from_probing_to_network_tx,
                    HoprPseudonym::random(),
                    ApplicationDataIn {
                        data: app_data,
                        packet_info: Default::default(),
                    },
                )
                .await;
            anyhow::ensure!(matches!(result, ProbeDispatch::Consumed), "ping should be consumed");

            // The probe should reply with a Pong on the network channel
            let (routing, data_out) = tokio::time::timeout(Duration::from_secs(2), from_probing_to_network_rx.next())
                .await
                .context("timeout waiting for pong")?
                .context("probe should send pong reply")?;

            // Verify it's a Return routing (SURB-based reply)
            anyhow::ensure!(
                matches!(routing, DestinationRouting::Return(_)),
                "pong should use Return routing, got: {routing:?}"
            );

            // Verify the payload is a Pong with the same nonce
            let response_msg: Message = data_out.data.try_into().context("converting response to Message")?;
            anyhow::ensure!(
                matches!(response_msg, Message::Probe(NeighborProbe::Pong(n)) if n == ping_nonce),
                "response should be Pong with matching nonce"
            );

            Ok(())
        })
        .await
    }

    #[tokio::test]
    // #[tracing_test::traced_test]
    async fn probe_should_pass_through_non_associated_tags() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(20),
            interval: std::time::Duration::from_secs(0),
            ..Default::default()
        };

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new({
                let mut neighbors = VecDeque::new();
                neighbors.push_back(NEIGHBOURS.clone());
                neighbors
            })),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store.clone(), move |iface: TestInterface| async move {
            let probe_classifier = iface.probe_classifier;
            let from_probing_to_network_tx = iface.from_probing_to_network_tx;

            let expected_data = ApplicationData::new(Tag::MAX, b"Hello, this is a test message!")?;

            let result = probe_classifier
                .classify(
                    from_probing_to_network_tx,
                    HoprPseudonym::random(),
                    ApplicationDataIn {
                        data: expected_data.clone(),
                        packet_info: Default::default(),
                    },
                )
                .await;

            match result {
                ProbeDispatch::Passthrough(_, actual) => assert_eq!(actual.data, expected_data),
                ProbeDispatch::Consumed => anyhow::bail!("expected Passthrough, got Consumed"),
            }

            Ok(())
        })
        .await
    }

    /// How a probe gets triggered inside the test: either via the manual ping channel
    /// (for neighbor probes) or by injecting a single [`ProbeRouting::Looping`] into the
    /// probing traffic generator (for loopback probes).
    #[derive(Clone)]
    enum TestProbeStrategy {
        ManualNeighbor,
        ImmediateNeighbor {
            store: PeerStore,
        },
        OneShotLoopback {
            routing: DestinationRouting,
            path_id: hopr_api::types::internal::routing::PathId,
        },
        /// Offers neighbor probes only while the generator itself is alive, like a generator whose
        /// stream goes idle for good once the handles the generator owns are dropped.
        NeighborWhileOwned(Arc<()>),
    }

    impl hopr_api::ct::ProbingTrafficGeneration for TestProbeStrategy {
        fn build(&self) -> futures::stream::BoxStream<'static, hopr_api::ct::ProbeRouting> {
            match self {
                Self::ManualNeighbor => Box::pin(futures::stream::pending()),
                Self::ImmediateNeighbor { store } => {
                    let peers: Vec<OffchainPublicKey> =
                        store.get_peers.write().unwrap().pop_front().unwrap_or_default();
                    Box::pin(futures::StreamExt::chain(
                        futures::stream::iter(peers.into_iter().map(|peer| {
                            ProbeRouting::Neighbor(DestinationRouting::Forward {
                                destination: Box::new(peer.into()),
                                pseudonym: Some(HoprPseudonym::random()),
                                forward_options: RoutingOptions::Hops(0.try_into().expect("0 is a valid u8")),
                                return_options: Some(RoutingOptions::Hops(0.try_into().expect("0 is a valid u8"))),
                            })
                        })),
                        futures::stream::pending(),
                    ))
                }
                Self::OneShotLoopback { routing, path_id } => {
                    let probe = hopr_api::ct::ProbeRouting::Looping((routing.clone(), *path_id));
                    Box::pin(futures::StreamExt::chain(
                        futures::stream::iter(std::iter::once(probe)),
                        futures::stream::pending(),
                    ))
                }
                Self::NeighborWhileOwned(owner) => {
                    let owner = Arc::downgrade(owner);
                    let while_owned = futures::stream::repeat_with(move || owner.upgrade().is_some())
                        .take_while(|alive| futures::future::ready(*alive))
                        .map(|_| {
                            ProbeRouting::Neighbor(DestinationRouting::Forward {
                                destination: Box::new(NEIGHBOURS[0].into()),
                                pseudonym: Some(HoprPseudonym::random()),
                                forward_options: RoutingOptions::Hops(0.try_into().expect("0 is a valid u8")),
                                return_options: Some(RoutingOptions::Hops(0.try_into().expect("0 is a valid u8"))),
                            })
                        });
                    Box::pin(futures::StreamExt::chain(while_owned, futures::stream::pending()))
                }
            }
        }
    }

    /// The stream built from a generator must keep running after `continuously_scan` returns: a
    /// generator whose stream depends on handles the generator owns would otherwise stop probing.
    #[tokio::test]
    async fn probe_should_keep_the_traffic_generator_alive_while_scanning() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::from_secs(0),
            ..Default::default()
        };

        let probing_allocator = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )
        .expect("tag allocators should be created")
        .into_iter()
        .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
        .expect("probing allocator should exist");

        let (to_network_tx, mut to_network_rx) =
            futures::channel::mpsc::channel::<(DestinationRouting, ApplicationDataOut)>(100);
        let (_manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(100);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, _classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(
                to_network_tx,
                manual_probe_rx,
                TestProbeStrategy::NeighborWhileOwned(Arc::new(())),
                store,
            )
            .await;

        let emitted = tokio::time::timeout(Duration::from_secs(1), to_network_rx.next()).await;
        jhs.abort_all();

        anyhow::ensure!(
            matches!(emitted, Ok(Some(_))),
            "no probe was emitted after the scan started"
        );
        Ok(())
    }

    /// Regression test for hoprnet/hoprnet#7972: each probe type must be emitted with the
    /// exact SURB count it actually consumes — no more, no less — so the path planner does
    /// not resolve (and the SURB store does not accumulate) unused return paths.
    ///
    /// - Neighbor probe: 1 SURB (zero-hop pong return).
    /// - Loopback probe: 0 SURBs (self-routed, never replied to).
    #[rstest::rstest]
    #[case::neighbor_probe_requests_one_surb(TestProbeStrategy::ManualNeighbor, 1)]
    #[case::loopback_probe_requests_zero_surbs(
        TestProbeStrategy::OneShotLoopback {
            routing: DestinationRouting::Forward {
                destination: Box::new((*OFFCHAIN_KEYPAIR.public()).into()),
                pseudonym: Some(HoprPseudonym::random()),
                forward_options: RoutingOptions::Hops(1.try_into().expect("1 is a valid u8")),
                return_options: None,
            },
            path_id: [1, 2, 3, 4, 5],
        },
        0,
    )]
    #[tokio::test]
    /// Check emitted probe SURB counts for configured path lengths and enabled probe modes.
    async fn probe_should_emit_with_expected_surb_count(
        #[case] strategy: TestProbeStrategy,
        #[case] expected_max_surbs: usize,
        #[values(true, false)] reply: bool,
    ) -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::from_secs(0),
            ..Default::default()
        };

        // Wire up a full probing harness with the parameterized strategy injected as the
        // traffic generator. Mirrors `test_with_probing` but allows arbitrary `ProbingTrafficGeneration`.
        let tag_allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )
        .expect("tag allocators should be created");
        let probing_allocator = tag_allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .expect("probing allocator should exist");

        let probe = Probe::new(cfg, probing_allocator);

        let (from_probing_to_network_tx, mut from_probing_to_network_rx) =
            futures::channel::mpsc::channel::<(DestinationRouting, ApplicationDataOut)>(100);
        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(100);

        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        // Kick off the probing process before triggering — the strategy's stream drives
        // the loopback case, and we push to `manual_probe_tx` below for the neighbor case.
        let is_manual = matches!(strategy, TestProbeStrategy::ManualNeighbor);
        let (jhs, classifier) = probe
            .continuously_scan(from_probing_to_network_tx, manual_probe_rx, strategy, store.clone())
            .await;

        if is_manual {
            let (tx, _rx) = futures::channel::mpsc::channel::<std::result::Result<Duration, ()>>(128);
            manual_probe_tx
                .send(ManualProbeRequest::Neighbor(NEIGHBOURS[0], PingQueryReplier::new(tx)))
                .await?;
        }

        let (routing, data_out) =
            tokio::time::timeout(std::time::Duration::from_secs(1), from_probing_to_network_rx.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("no probe emitted"))?;

        let packet_info = data_out
            .packet_info
            .ok_or_else(|| anyhow::anyhow!("probe must carry explicit OutgoingPacketInfo"))?;
        assert_eq!(
            packet_info.max_surbs_in_packet, expected_max_surbs,
            "probe must request exactly {expected_max_surbs} SURB(s)"
        );

        let pseudonym = match routing {
            DestinationRouting::Forward { pseudonym, .. } => pseudonym.context("probe pseudonym")?,
            _ => anyhow::bail!("probe must have forward routing"),
        };
        let tag = data_out.data.application_tag;
        let nonce = if is_manual {
            match Message::try_from(data_out.data.clone())? {
                Message::Probe(NeighborProbe::Ping(nonce)) => Some(nonce),
                _ => anyhow::bail!("neighbor probe must be a ping"),
            }
        } else {
            None
        };
        // The receiver can wake before the producer finishes registering the outbound probe.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let registered = if let Some(nonce) = nonce {
                    classifier
                        .active_neighbor_probes
                        .get(&(pseudonym, NeighborProbe::Ping(nonce)))
                        .await
                        .is_some()
                } else {
                    classifier.active_path_probes.get(&tag).await.is_some()
                };
                if registered {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        if reply {
            let data = if let Some(nonce) = nonce {
                Message::Probe(NeighborProbe::Pong(nonce)).try_into()?
            } else {
                data_out.data.clone()
            };
            for _ in 0..2 {
                classifier
                    .classify(
                        futures::sink::drain(),
                        pseudonym,
                        ApplicationDataIn {
                            data: data.clone(),
                            packet_info: Default::default(),
                        },
                    )
                    .await;
            }
        }
        tokio::time::sleep(cfg.timeout * 2).await;
        classifier.active_neighbor_probes.run_pending_tasks().await;
        classifier.active_path_probes.run_pending_tasks().await;
        jhs.abort_all();
        if is_manual {
            let outcomes = store
                .on_finished
                .read()
                .map_err(|_| anyhow::anyhow!("probe graph lock poisoned"))?;
            assert_eq!(outcomes.len(), 1, "duplicate replies must not update the graph twice");
            assert_eq!(outcomes[0].0, NEIGHBOURS[0]);
            assert_eq!(outcomes[0].1.is_ok(), reply);
        }
        assert_eq!(classifier.active_neighbor_probes.entry_count(), 0);
        assert_eq!(classifier.active_path_probes.entry_count(), 0);
        Ok(())
    }

    /// A caller-supplied loopback path, injected through the manual probe channel rather
    /// than the background traffic generator, reaches the pipeline as `ProbeRouting::Looping`
    /// and gets registered in `active_path_probes` the same way a background-generated one does.
    #[tokio::test]
    async fn a_manually_injected_loopback_reaches_the_pipeline_and_registers_its_tag() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let mut manual = iface.manual_probe_tx;
            let routing = DestinationRouting::Forward {
                destination: Box::new((*OFFCHAIN_KEYPAIR.public()).into()),
                pseudonym: Some(HoprPseudonym::random()),
                forward_options: RoutingOptions::Hops(1.try_into().expect("1 is a valid u8")),
                return_options: None,
            };
            let path_id: hopr_api::types::internal::routing::PathId = [1, 2, 3, 4, 5];
            manual.send(ManualProbeRequest::Loopback(routing, path_id)).await?;

            let mut outbound = iface.from_probing_to_network_rx;
            let (_routing, data_out) = tokio::time::timeout(std::time::Duration::from_secs(1), outbound.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("no probe emitted"))?;

            let packet_info = data_out
                .packet_info
                .ok_or_else(|| anyhow::anyhow!("probe must carry explicit OutgoingPacketInfo"))?;
            assert_eq!(
                packet_info.max_surbs_in_packet, 0,
                "a loopback probe must request zero SURBs (self-routed, never replied to)"
            );

            let tag = data_out.data.application_tag;
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if iface.probe_classifier.active_path_probes.get(&tag).await.is_some() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await?;

            anyhow::Ok(())
        })
        .await
    }

    /// A second manually injected loopback probe is emitted right after the first, even while the
    /// pacing dial is set to an interval far longer than the test's own timeout -- both join the
    /// emission stream after the pacing gate, the same way manual neighbor pings always have. A
    /// single injected item alone wouldn't catch a regression here: `paced()` never delays the
    /// first item it ever sees ("The first item is not delayed"), so only a *second* item proves
    /// the gap isn't being applied. Regression guard for routing a manual loopback through
    /// `paced()` instead of merging it in afterward.
    #[tokio::test]
    async fn a_second_manually_injected_loopback_is_not_delayed_by_the_pacing_dial() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(500),
            interval: std::time::Duration::ZERO,
            pace: std::time::Duration::from_secs(5),
            ..Default::default()
        };
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let mut manual = iface.manual_probe_tx;
            let make_request = || {
                let routing = DestinationRouting::Forward {
                    destination: Box::new((*OFFCHAIN_KEYPAIR.public()).into()),
                    pseudonym: Some(HoprPseudonym::random()),
                    forward_options: RoutingOptions::Hops(1.try_into().expect("1 is a valid u8")),
                    return_options: None,
                };
                let path_id: hopr_api::types::internal::routing::PathId = [1, 2, 3, 4, 5];
                ManualProbeRequest::Loopback(routing, path_id)
            };

            let mut outbound = iface.from_probing_to_network_rx;

            let assert_is_loopback = |data_out: &ApplicationDataOut, which: &str| -> anyhow::Result<()> {
                let packet_info = data_out
                    .packet_info
                    .with_context(|| format!("{which} probe must carry explicit OutgoingPacketInfo"))?;
                anyhow::ensure!(
                    packet_info.max_surbs_in_packet == 0,
                    "{which} probe must be the injected loopback (zero SURBs), not a background-generated item"
                );
                Ok(())
            };

            manual.send(make_request()).await?;
            let (_routing, data_out) = tokio::time::timeout(std::time::Duration::from_millis(200), outbound.next())
                .await
                .context("the first manually injected loopback must be emitted promptly")?
                .ok_or_else(|| anyhow::anyhow!("no probe emitted for the first request"))?;
            assert_is_loopback(&data_out, "first")?;

            manual.send(make_request()).await?;
            let (_routing, data_out) = tokio::time::timeout(std::time::Duration::from_millis(200), outbound.next())
                .await
                .context("a second manually injected loopback must also be emitted well within the 5s pace interval")?
                .ok_or_else(|| anyhow::anyhow!("no probe emitted for the second request"))?;
            assert_is_loopback(&data_out, "second")?;

            anyhow::Ok(())
        })
        .await
    }

    /// A manual loopback whose routing is `Return` (not a genuine self-loop) is a caller bug,
    /// mirroring the rejection `ProbeRouting::Neighbor` already applies to its own logical-error
    /// case: log-and-drop, never emit the packet, never register a path-probe tag. Without this,
    /// the request would time out and be recorded as a false-negative edge measurement
    /// (`ProbeLoopbackTimeout`) under the caller's `path_id`, indistinguishable from a real dead
    /// edge.
    #[tokio::test]
    async fn a_manual_loopback_with_return_routing_is_dropped_not_emitted() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        test_with_probing(cfg, store, move |iface: TestInterface| async move {
            let mut manual = iface.manual_probe_tx;
            let bogus_routing = DestinationRouting::Return(HoprPseudonym::random().into());
            let path_id: hopr_api::types::internal::routing::PathId = [9, 9, 9, 9, 9];

            manual
                .send(ManualProbeRequest::Loopback(bogus_routing, path_id))
                .await?;

            let mut outbound = iface.from_probing_to_network_rx;
            let emitted = tokio::time::timeout(std::time::Duration::from_millis(300), outbound.next()).await;
            anyhow::ensure!(
                emitted.is_err(),
                "a Return-routed loopback must never be emitted onto the network, got {emitted:?}"
            );
            anyhow::ensure!(
                iface.probe_classifier.active_path_probes.entry_count() == 0,
                "a rejected loopback must never register a path-probe tag"
            );

            anyhow::Ok(())
        })
        .await
    }

    /// A sink whose every send fails outright, for forcing the loopback-emit send-failure path
    /// without relying on egress backpressure (unlike `NeverReady`, which just never completes).
    #[derive(Clone, Default)]
    struct AlwaysErrSink;

    impl futures::Sink<(DestinationRouting, ApplicationDataOut)> for AlwaysErrSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(
            self: std::pin::Pin<&mut Self>,
            _item: (DestinationRouting, ApplicationDataOut),
        ) -> Result<(), Self::Error> {
            Err(std::io::Error::other("forced send failure"))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Like `AlwaysErrSink`, but records the tag of the item it rejected and notifies a waiter --
    /// so a test can wait on its own send attempt instead of a process-wide drop counter (which
    /// another test's identical failure path could also advance).
    #[derive(Clone)]
    struct NotifyingErrSink {
        sent_tag: Arc<std::sync::Mutex<Option<Tag>>>,
        attempted: Arc<tokio::sync::Notify>,
    }

    impl futures::Sink<(DestinationRouting, ApplicationDataOut)> for NotifyingErrSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(
            self: std::pin::Pin<&mut Self>,
            item: (DestinationRouting, ApplicationDataOut),
        ) -> Result<(), Self::Error> {
            *self.sent_tag.lock().expect("sent_tag mutex poisoned") = Some(item.1.data.application_tag);
            self.attempted.notify_one();
            Err(std::io::Error::other("forced send failure"))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn loopback_routing_to_self() -> DestinationRouting {
        DestinationRouting::Forward {
            destination: Box::new((*OFFCHAIN_KEYPAIR.public()).into()),
            pseudonym: Some(HoprPseudonym::random()),
            forward_options: RoutingOptions::Hops(1.try_into().expect("1 is a valid u8")),
            return_options: None,
        }
    }

    /// `Pinger::loopback` is fire-and-forget by design (#8884/#8885 depend on that staying true),
    /// so a send failure on the probe lane is otherwise invisible. This asserts the drop is at
    /// least countable by a metrics/debug consumer.
    #[tokio::test]
    async fn a_manual_loopback_increments_the_drop_counter_when_the_probe_lane_send_fails() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, _classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(AlwaysErrSink, manual_probe_rx, TestProbeStrategy::ManualNeighbor, store)
            .await;

        let before = loopback_send_failed_drop_count();

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [1, 2, 3, 4, 5],
            ))
            .await?;

        let counted = tokio::time::timeout(Duration::from_secs(1), async {
            while loopback_send_failed_drop_count() == before {
                tokio::task::yield_now().await;
            }
        })
        .await;

        jhs.abort_all();
        counted.context("the send-failure drop must be counted")?;
        Ok(())
    }

    /// Same observability gap as above, for the tag-pool-exhaustion drop path.
    #[tokio::test]
    async fn a_manual_loopback_increments_the_drop_counter_when_the_tag_pool_is_exhausted() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        // A single-tag partition: hold the only tag ourselves first so the probe's own
        // `tag_allocator.allocate()` call is guaranteed to find the pool exhausted.
        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..ReservedTag::range().end + 2,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 1),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 1),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;
        let _held = probing_allocator
            .allocate()
            .ok_or_else(|| anyhow::anyhow!("the single tag should be allocatable"))?;

        let (to_network_tx, _to_network_rx) =
            futures::channel::mpsc::channel::<(DestinationRouting, ApplicationDataOut)>(8);
        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, _classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(to_network_tx, manual_probe_rx, TestProbeStrategy::ManualNeighbor, store)
            .await;

        let before = loopback_tag_pool_exhausted_drop_count();

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [1, 2, 3, 4, 5],
            ))
            .await?;

        let counted = tokio::time::timeout(Duration::from_secs(1), async {
            while loopback_tag_pool_exhausted_drop_count() == before {
                tokio::task::yield_now().await;
            }
        })
        .await;

        jhs.abort_all();
        counted.context("the tag-pool-exhausted drop must be counted")?;
        Ok(())
    }

    /// Worst-case queueing bound for a manual loopback under `pace: 0` with a saturated probe
    /// lane -- distinct from `a_second_manually_injected_loopback_is_not_delayed_by_the_pacing_dial`
    /// above, which already guards the pacing-gate-bypass regression using a nonzero pace; with
    /// `pace: 0` the `paced()` gate costs nothing regardless of which stream it sits on
    /// (`gap == Duration::ZERO`), so this test cannot and does not re-prove that bypass. What it
    /// bounds instead is purely the lane + concurrency saturation case.
    ///
    /// `MAXIMUM_PROBE_MSG_OUTGOING_BUFFER_SIZE` -- production's *default* probe-lane bound,
    /// defined in `transport/hopr/src/constants.rs` (this crate is generic over whatever sink the
    /// caller wires in, so it does not define the constant itself; operators can also raise it up
    /// to `MAXIMUM_CONFIGURED_PROBE_LANE_CAPACITY` = 32) -- is 16; `DEFAULT_MAX_PARALLEL_PROBES`
    /// (this crate's own `ProbeConfig` default) is 50. `for_each_concurrent` never runs more than
    /// `max_parallel_probes` item-futures at once regardless of the sink's exact backpressure
    /// mechanics, so at most 16 + 50 = 66 background probes can ever be queued or in flight ahead
    /// of a manual loopback. (The test's own `futures::channel::mpsc` has a higher effective
    /// capacity than its bound alone -- each live sender clone reserves an extra slot, so items
    /// enqueue and the producer task parks at flush rather than blocking on a literally-full
    /// buffer the way production's strict-capacity sink would; this changes the queueing
    /// mechanics but not the 66 upper bound, since that bound comes from the concurrency limit,
    /// not from exactly how the sink blocks.) Draining on the order of 66 in-memory channel items
    /// involves no real network I/O, so it should take low milliseconds; 5s is a 100x+ generous
    /// margin that still catches genuine unbounded starvation, e.g. a merge that starves the
    /// manual branch indefinitely under load.
    #[tokio::test]
    async fn a_manual_loopback_is_bounded_by_the_lane_and_concurrency_limits_under_zero_pace() -> anyhow::Result<()> {
        use anyhow::Context;

        const PRODUCTION_PROBE_LANE_CAPACITY: usize = 16;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_secs(5),
            interval: std::time::Duration::ZERO,
            pace: std::time::Duration::ZERO,
            ..Default::default()
        };
        let max_parallel_probes = cfg.max_parallel_probes;
        anyhow::ensure!(
            max_parallel_probes == 50,
            "test's documented worst case assumes the crate's own default of 50 (DEFAULT_MAX_PARALLEL_PROBES); the \
             default changed, update the bound"
        );

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (to_network_tx, mut to_network_rx) =
            futures::channel::mpsc::channel::<(DestinationRouting, ApplicationDataOut)>(PRODUCTION_PROBE_LANE_CAPACITY);
        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        // Keeps the background generator alive only for this test's duration.
        let owner = Arc::new(());
        let (jhs, _classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(
                to_network_tx,
                manual_probe_rx,
                TestProbeStrategy::NeighborWhileOwned(owner.clone()),
                store,
            )
            .await;

        // Let the unthrottled (`pace: 0`) generator saturate the lane (16) and the
        // `for_each_concurrent` pool (50) while nothing drains `to_network_rx`. This state never
        // grows past 66 pending items no matter how long we wait, since `for_each_concurrent`
        // self-limits to `max_parallel_probes`.
        tokio::time::sleep(Duration::from_millis(200)).await;

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [7, 7, 7, 7, 7],
            ))
            .await?;

        let worst_case_ahead = PRODUCTION_PROBE_LANE_CAPACITY + max_parallel_probes;

        let drained_before = tokio::time::timeout(Duration::from_secs(5), async {
            let mut drained = 0usize;
            loop {
                let (_, data_out) = to_network_rx.next().await.expect("the generator keeps the lane fed");
                // Neighbor probes always request 1 SURB; a loopback probe always requests 0 (see
                // the SURB-count regression test above) -- a reliable discriminator.
                if data_out.packet_info.map(|i| i.max_surbs_in_packet) == Some(0) {
                    break drained;
                }
                drained += 1;
            }
        })
        .await;

        drop(owner);
        jhs.abort_all();

        let drained_before =
            drained_before.context("the manual loopback must surface within a bounded drain of the saturated lane")?;

        anyhow::ensure!(
            drained_before <= worst_case_ahead * 4,
            "expected roughly at most {worst_case_ahead} background probes ahead of the manual loopback (lane \
             {PRODUCTION_PROBE_LANE_CAPACITY} + concurrency {max_parallel_probes}), got {drained_before}"
        );

        Ok(())
    }

    /// A sink that places a loopback packet on the wire immediately (`start_send` succeeds and
    /// forwards the item) but keeps the outer `send(..).await` itself pending until released.
    /// This models the gap a reply could race: the packet is observably out, but the Emit task
    /// has not yet observed `send`'s own `Ok`.
    ///
    /// Single-probe-in-flight only: the shared gate keeps just the most recently registered
    /// waker, so two concurrent sends through clones of the same sink would race each other's
    /// wakeups. Fine for this test (one manual loopback at a time); do not reuse it for a
    /// concurrency test without fixing that first.
    #[derive(Clone)]
    struct GatedLoopbackSink {
        inner: futures::channel::mpsc::UnboundedSender<(DestinationRouting, ApplicationDataOut)>,
        started: Arc<tokio::sync::Notify>,
        gate: Arc<std::sync::Mutex<futures::channel::oneshot::Receiver<()>>>,
    }

    impl futures::Sink<(DestinationRouting, ApplicationDataOut)> for GatedLoopbackSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(
            self: std::pin::Pin<&mut Self>,
            item: (DestinationRouting, ApplicationDataOut),
        ) -> Result<(), Self::Error> {
            self.inner
                .unbounded_send(item)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            self.started.notify_one();
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            let mut gate = self.gate.lock().expect("gate mutex poisoned");
            match std::future::Future::poll(std::pin::Pin::new(&mut *gate), cx) {
                std::task::Poll::Ready(_) => std::task::Poll::Ready(Ok(())),
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// `classify` can run concurrently with the Emit task that sends a loopback probe, so a reply
    /// arriving in the gap between the probe packet going out and the Emit task's own
    /// `send(..).await` resolving to `Ok` must still find the registration. Before the fix,
    /// `active_path_probes` was populated only after `send(..).await` resolved, so a reply racing
    /// that resolution found no entry -- and once the belatedly-inserted entry itself expired, the
    /// listener wrongly recorded `ProbeLoopbackTimeout` for a probe that actually succeeded. The
    /// `GatedLoopbackSink` holds `poll_flush` pending after already accepting the item, modeling
    /// that gap deterministically instead of relying on a real race.
    #[tokio::test]
    async fn a_manual_loopback_registers_its_tag_before_the_send_call_resolves() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (inner_tx, mut inner_rx) = futures::channel::mpsc::unbounded();
        let started = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = futures::channel::oneshot::channel();
        let sink = GatedLoopbackSink {
            inner: inner_tx,
            started: started.clone(),
            gate: Arc::new(std::sync::Mutex::new(release_rx)),
        };

        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(sink, manual_probe_rx, TestProbeStrategy::ManualNeighbor, store)
            .await;

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [3, 3, 3, 3, 3],
            ))
            .await?;

        // The probe packet is now on the wire (`start_send` ran), but the Emit task's own
        // `send(..).await` is still pending behind the gate.
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .context("the gated sink should observe the loopback packet")?;

        let (_routing, data_out) = tokio::time::timeout(Duration::from_secs(1), inner_rx.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no probe observed on the wire"))?;
        let tag = data_out.data.application_tag;

        anyhow::ensure!(
            classifier.active_path_probes.get(&tag).await.is_some(),
            "the loopback tag must be registered before the send call resolves, not merely eventually"
        );

        let _ = release_tx.send(());
        jhs.abort_all();
        Ok(())
    }

    /// A probe whose send is still pending when its entry's TTL fires (e.g. the egress lane stayed
    /// full for the whole timeout window) must not be recorded as `ProbeLoopbackTimeout` -- it was
    /// never actually given a chance to fail or succeed. Before the fix, the TTL clock started at
    /// registration (ahead of `send`, by design -- see the previous test), so a slow send could
    /// expire and record a false timeout for a probe that might still go on to succeed.
    #[tokio::test]
    async fn a_pending_loopback_send_is_not_recorded_as_a_path_timeout() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(50),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (inner_tx, mut inner_rx) = futures::channel::mpsc::unbounded();
        let started = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = futures::channel::oneshot::channel();
        let sink = GatedLoopbackSink {
            inner: inner_tx,
            started: started.clone(),
            gate: Arc::new(std::sync::Mutex::new(release_rx)),
        };

        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(sink, manual_probe_rx, TestProbeStrategy::ManualNeighbor, store.clone())
            .await;

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [5, 5, 5, 5, 5],
            ))
            .await?;

        // The probe is on the wire and registered, but the Emit task's own `send(..).await` is
        // held pending behind the gate for the rest of this test -- it never resolves.
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .context("the gated sink should observe the loopback packet")?;
        let (_routing, data_out) = tokio::time::timeout(Duration::from_secs(1), inner_rx.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no probe observed on the wire"))?;
        let tag = data_out.data.application_tag;

        // Let the TTL fire while the send is still pending, then force the cache to process it.
        tokio::time::sleep(cfg.timeout * 3).await;
        classifier.active_path_probes.run_pending_tasks().await;

        anyhow::ensure!(
            classifier.active_path_probes.get(&tag).await.is_none(),
            "the entry should have expired"
        );
        assert_eq!(
            store.loopback_timeouts.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an unconfirmed (still-pending) send must not be recorded as a path timeout"
        );

        let _ = release_tx.send(());
        jhs.abort_all();
        Ok(())
    }

    /// A reply that classifies and consumes the registration while the send is still pending must
    /// stay consumed: the later confirmation step must not resurrect it. Before the fix, confirming
    /// unconditionally re-inserted the entry, so a reply racing the confirmation in this direction
    /// would bring back an already-settled probe and risk crediting it twice or, once its fresh TTL
    /// fired, recording a false timeout for a probe that had already succeeded.
    #[tokio::test]
    async fn a_reply_that_races_confirmation_is_not_resurrected() -> anyhow::Result<()> {
        use anyhow::Context;

        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(200),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (inner_tx, mut inner_rx) = futures::channel::mpsc::unbounded();
        let started = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = futures::channel::oneshot::channel();
        let sink = GatedLoopbackSink {
            inner: inner_tx,
            started: started.clone(),
            gate: Arc::new(std::sync::Mutex::new(release_rx)),
        };

        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let (jhs, classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(sink, manual_probe_rx, TestProbeStrategy::ManualNeighbor, store.clone())
            .await;

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [7, 7, 7, 7, 7],
            ))
            .await?;

        // The probe is on the wire and registered, but the Emit task's own `send(..).await` is
        // still held pending behind the gate.
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .context("the gated sink should observe the loopback packet")?;
        let (_routing, data_out) = tokio::time::timeout(Duration::from_secs(1), inner_rx.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no probe observed on the wire"))?;
        let tag = data_out.data.application_tag;

        // The reply arrives and is classified -- consuming the registration -- before the Emit
        // task ever observes `send`'s own `Ok` and runs its confirmation step.
        classifier
            .classify(
                futures::sink::drain(),
                HoprPseudonym::random(),
                ApplicationDataIn {
                    data: data_out.data.clone(),
                    packet_info: Default::default(),
                },
            )
            .await;
        anyhow::ensure!(
            classifier.active_path_probes.get(&tag).await.is_none(),
            "the reply should have consumed the registration"
        );

        // Only now does the Emit task's `send(..).await` resolve and run confirmation. Don't
        // assert on the registration's absence right after a short sleep here -- that would only
        // prove confirmation hadn't run *yet*, not that it won't resurrect the registration once
        // it does. Let what would be the confirmed entry's TTL pass, then force the cache to
        // sweep it: that is the one assertion a resurrection can't sneak past, regardless of
        // how long confirmation itself takes to run.
        let _ = release_tx.send(());
        tokio::time::sleep(cfg.timeout * 3).await;
        classifier.active_path_probes.run_pending_tasks().await;
        anyhow::ensure!(
            classifier.active_path_probes.get(&tag).await.is_none(),
            "confirmation must not resurrect a registration a reply already consumed"
        );
        assert_eq!(
            store.loopback_timeouts.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a resurrected registration must not go on to record a false path timeout"
        );

        jhs.abort_all();
        Ok(())
    }

    /// A send failure must not leave a dangling `active_path_probes` entry behind -- the
    /// registration added ahead of the send (previous test) has to be undone if the send itself
    /// never went out, or the entry would sit there until it times out and gets wrongly recorded
    /// as a `ProbeLoopbackTimeout` for a probe that was never actually emitted.
    #[tokio::test]
    async fn a_failed_loopback_send_leaves_no_registered_tag() -> anyhow::Result<()> {
        use anyhow::Context;

        // A timeout far longer than this test's own 1s poll window: the assertion below must be
        // satisfied by an explicit, prompt removal on send failure, not by the cache's own TTL
        // eviction happening to land first (which would also wrongly record a `ProbeLoopbackTimeout`
        // for what was actually a send failure).
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_secs(10),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let allocators = hopr_transport_tag_allocator::create_allocators(
            ReservedTag::range().end..u16::MAX as u64 + 1,
            [
                (hopr_transport_tag_allocator::Usage::SessionTerminalTelemetry, 4000),
                (hopr_transport_tag_allocator::Usage::ProvingTelemetry, 10000),
            ],
        )?;
        let probing_allocator = allocators
            .into_iter()
            .find_map(|(u, alloc)| matches!(u, hopr_transport_tag_allocator::Usage::ProvingTelemetry).then_some(alloc))
            .ok_or_else(|| anyhow::anyhow!("probing allocator should exist"))?;

        let (mut manual_probe_tx, manual_probe_rx) = futures::channel::mpsc::channel::<ManualProbeRequest>(8);
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let before = loopback_send_failed_drop_count();
        let sink = NotifyingErrSink {
            sent_tag: Arc::new(std::sync::Mutex::new(None)),
            attempted: Arc::new(tokio::sync::Notify::new()),
        };

        let (jhs, classifier) = Probe::new(cfg, probing_allocator)
            .continuously_scan(sink.clone(), manual_probe_rx, TestProbeStrategy::ManualNeighbor, store)
            .await;

        manual_probe_tx
            .send(ManualProbeRequest::Loopback(
                loopback_routing_to_self(),
                [4, 4, 4, 4, 4],
            ))
            .await?;

        // Wait on this test's own send attempt, not the process-wide drop counter: another test's
        // identical failure path could advance that counter first and let this check pass on a
        // cache that was never exercised by this test's own probe.
        tokio::time::timeout(Duration::from_secs(1), sink.attempted.notified())
            .await
            .context("this test's own loopback send must be attempted")?;
        let tag = sink
            .sent_tag
            .lock()
            .expect("sent_tag mutex poisoned")
            .ok_or_else(|| anyhow::anyhow!("the sink recorded no tag for its rejected send"))?;

        let cleaned_up = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if classifier.active_path_probes.get(&tag).await.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;

        jhs.abort_all();
        cleaned_up.context("a failed send must not leave a dangling active_path_probes entry")?;
        anyhow::ensure!(
            loopback_send_failed_drop_count() > before,
            "the send-failure drop must be counted"
        );
        Ok(())
    }

    #[tokio::test]
    /// A timed-out neighbor probe notifies its caller and updates the graph exactly once.
    async fn neighbor_expiry_updates_the_graph_once() -> anyhow::Result<()> {
        let cfg = ProbeConfig {
            timeout: std::time::Duration::from_millis(10),
            interval: std::time::Duration::ZERO,
            ..Default::default()
        };
        let store = PeerStore {
            me: *OFFCHAIN_KEYPAIR.public(),
            get_peers: Arc::new(RwLock::new(VecDeque::new())),
            on_finished: Arc::new(RwLock::new(Vec::new())),
            loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        test_with_probing(cfg, store.clone(), move |iface: TestInterface| async move {
            let mut manual = iface.manual_probe_tx;
            let (tx, mut rx) = futures::channel::mpsc::channel(8);
            manual
                .send(ManualProbeRequest::Neighbor(NEIGHBOURS[0], PingQueryReplier::new(tx)))
                .await?;
            // Consume the outbound packet without returning a pong.
            let mut outbound = iface.from_probing_to_network_rx;
            tokio::time::timeout(std::time::Duration::from_secs(2), outbound.next()).await?;
            tokio::time::sleep(cfg.timeout * 2).await;
            iface.probe_classifier.active_neighbor_probes.run_pending_tasks().await;
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.next()).await?;
            assert!(matches!(result, Some(Err(()))));
            Ok(())
        })
        .await?;
        let outcomes = store
            .on_finished
            .read()
            .map_err(|_| anyhow::anyhow!("probe graph lock poisoned"))?;
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].0, NEIGHBOURS[0]);
        assert!(outcomes[0].1.is_err());
        Ok(())
    }

    type PongItem = (DestinationRouting, ApplicationDataOut);

    /// A sink that never becomes ready, like a permanently full egress lane.
    struct NeverReady;

    impl futures::Sink<PongItem> for NeverReady {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: PongItem) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    fn pong_test_classifier() -> ProbeClassifierState<PeerStore> {
        ProbeClassifierState {
            active_neighbor_probes: moka::future::Cache::new(1),
            active_path_probes: moka::future::Cache::new(1),
            network_graph: PeerStore {
                me: *OFFCHAIN_KEYPAIR.public(),
                get_peers: Arc::new(RwLock::new(VecDeque::new())),
                on_finished: Arc::new(RwLock::new(Vec::new())),
                loopback_timeouts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            pending_pongs: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PONGS)),
        }
    }

    fn ping_in() -> anyhow::Result<ApplicationDataIn> {
        Ok(ApplicationDataIn {
            data: Message::Probe(NeighborProbe::random_nonce()).try_into()?,
            packet_info: Default::default(),
        })
    }

    #[tokio::test]
    async fn ping_must_not_block_the_dispatcher_when_the_pong_cannot_be_placed() -> anyhow::Result<()> {
        let classifier = pong_test_classifier();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            classifier.classify(NeverReady, HoprPseudonym::random(), ping_in()?),
        )
        .await?;
        assert!(matches!(result, ProbeDispatch::Consumed));
        Ok(())
    }

    #[tokio::test]
    async fn pong_is_delivered_once_the_egress_lane_frees_up() -> anyhow::Result<()> {
        let classifier = pong_test_classifier();
        let pseudonym = HoprPseudonym::random();
        let (mut tx, mut rx) = futures::channel::mpsc::channel::<PongItem>(0);
        // Occupy the only slot of the lane.
        tx.try_send((
            DestinationRouting::Return(pseudonym.into()),
            ApplicationDataOut::with_no_packet_info(ApplicationData::new(Tag::MAX, b"filler")?),
        ))?;

        let result =
            tokio::time::timeout(Duration::from_secs(1), classifier.classify(tx, pseudonym, ping_in()?)).await?;
        assert!(matches!(result, ProbeDispatch::Consumed));

        // Free the lane: the filler comes out first, then the pong.
        tokio::time::timeout(Duration::from_secs(1), rx.next())
            .await?
            .expect("filler");
        let (routing, data) = tokio::time::timeout(Duration::from_secs(1), rx.next())
            .await?
            .expect("pong");
        assert!(matches!(routing, DestinationRouting::Return(_)));
        assert!(matches!(
            Message::try_from(data.data)?,
            Message::Probe(NeighborProbe::Pong(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn pongs_beyond_the_bound_are_dropped_without_blocking() -> anyhow::Result<()> {
        let classifier = pong_test_classifier();
        let drops = pong_pending_limit_drop_count();
        for _ in 0..MAX_PENDING_PONGS + 10 {
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                classifier.classify(NeverReady, HoprPseudonym::random(), ping_in()?),
            )
            .await?;
            assert!(matches!(result, ProbeDispatch::Consumed));
        }
        assert_eq!(classifier.pending_pongs.available_permits(), 0);
        assert!(pong_pending_limit_drop_count() >= drops + 10);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_pong_that_times_out_is_counted_and_releases_its_permit() -> anyhow::Result<()> {
        let classifier = pong_test_classifier();
        let drops = pong_timeout_drop_count();
        let result = classifier
            .classify(NeverReady, HoprPseudonym::random(), ping_in()?)
            .await;
        assert!(matches!(result, ProbeDispatch::Consumed));
        assert_eq!(classifier.pending_pongs.available_permits(), MAX_PENDING_PONGS - 1);

        tokio::time::sleep(PONG_SEND_TIMEOUT + Duration::from_secs(1)).await;
        assert!(pong_timeout_drop_count() > drops);
        assert_eq!(classifier.pending_pongs.available_permits(), MAX_PENDING_PONGS);
        Ok(())
    }
}
