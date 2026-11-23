//! Type-state builder for constructing a [`Hopr`] node.
//!
//! The builder guides construction through a series of mandatory phases:
//!
//! 1. **Identity** — `HoprBuilder` → `HoprBuilder::with_identity`
//! 2. **Configuration** — `HoprBuilderWithIdentity::with_config`
//! 3. **Component factories** — chain API, graph, network, and cover-traffic
//! 4. **Session server** (when the `session-exit` feature is enabled) — `HoprBuilderConfigured::with_session_exit`
//! 5. **Build** — `build_entry` for the source edge, `build_relay` for a relay, `build_exit` for an exit (a relay that
//!    also terminates Sessions).
//!
//! # Example
//!
//! ```rust,ignore
//! use hopr_lib::{config::HoprLibConfig, builder::{HoprBuilder, ChainKeypair, OffchainKeypair, Keypair}};
//!
//! let chain_key = ChainKeypair::random();
//! let offchain_key = OffchainKeypair::random();
//! let config = HoprLibConfig::default();
//!
//! let builder = HoprBuilder
//!     .with_identity(&chain_key, &offchain_key)
//!     .with_config(config)
//!     .with_chain_api(|_ctx| { /* ... */ todo!() })
//!     .with_graph(|_ctx| { /* ... */ todo!() })
//!     .with_network(|_ctx| Box::pin(async { /* ... */ Ok(todo!()) }))
//!     .with_cover_traffic(|_ctx| { /* ... */ todo!() });
//! ```

mod chain_wiring;

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use futures::{FutureExt, StreamExt};
pub use hopr_api::types::crypto::{
    keypairs::Keypair,
    prelude::{ChainKeypair, OffchainKeypair},
};
use hopr_api::{
    chain::{AnnouncementError, ChainInfo, HoprChainApi, SafeRegistrationError, StateSyncOptions, WinningProbability},
    ct::{CoverTrafficGeneration, ProbingTrafficGeneration},
    graph::HoprGraphApi,
    network::{BoxedProcessFn, NetworkStreamControl, NetworkView},
    node::{AtomicHoprState, HoprState, NodeOnchainIdentity, PixEvent, TicketEvent},
    tickets::TicketFactory,
    types::primitive::prelude::{Address, HoprBalance},
};
#[cfg(feature = "relay")]
use hopr_api::{
    tickets::TicketManagement,
    types::{chain::chain_events::ChainEvent, internal::prelude::ChannelDirection},
};
use hopr_transport::HoprTransport;
#[cfg(any(
    feature = "session-exit",
    all(feature = "session-entry", any(feature = "relay", feature = "raw-exit"))
))]
use hopr_transport::IncomingSession;
use hopr_utils::{
    network_types::{
        addr::is_public_address,
        crossfire_sink::{CrossfireSink, bounded_sink_channel},
    },
    runtime::{AbortableList, prelude::spawn},
};
use validator::Validate;

use crate::{
    Hopr, HoprLibError, HoprLibProcess, MIN_NATIVE_BALANCE, NODE_READY_TIMEOUT, SUGGESTED_NATIVE_BALANCE,
    config::HoprLibConfig, constants, helpers::BroadcastSenderSink,
};

// Disabled builds admit only the unit reporter in the build implementations below.
#[cfg(not(feature = "state-dump"))]
type Dump = ();
#[cfg(feature = "state-dump")]
pub use crate::state_dump::StateDumpFactory;

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_PROCESS_START_TIME:  hopr_api::types::telemetry::SimpleGauge =  hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_start_time",
        "The unix timestamp in seconds at which the process was started"
    ).unwrap();
    static ref METRIC_HOPR_LIB_VERSION:  hopr_api::types::telemetry::MultiGauge =  hopr_api::types::telemetry::MultiGauge::new(
        "hopr_lib_version",
        "Executed version of hopr-lib",
        &["version"]
    ).unwrap();
    static ref METRIC_HOPR_NODE_INFO:  hopr_api::types::telemetry::MultiGauge =  hopr_api::types::telemetry::MultiGauge::new(
        "hopr_node_addresses",
        "Node on-chain and off-chain addresses",
        &["peerid", "address", "safe_address", "module_address"]
    ).unwrap();
}

#[cfg(feature = "state-dump")]
use crate::state_dump::{SectionValue, StateDumpSection};

const PEER_DISCOVERY_CHANNEL_CAPACITY: usize = 2048;

type PeerDiscoveryRx =
    Arc<parking_lot::Mutex<Option<futures::stream::BoxStream<'static, (hopr_api::PeerId, Vec<hopr_api::Multiaddr>)>>>>;

/// What `into_parts` hands to the shared build path: the configured builder, the channels the
/// transport is wired to, and the tasks already spawned for them.
///
/// The session channels exist only when the session stack is compiled in, so a session-less entity
/// has no field to fill and no channel to carry. The admission sink is optional even then, because
/// a node built without a session server has nobody to ask.
struct BuildParts<Chain, Graph, Net, Ct, Dump = ()> {
    configured: HoprBuilderConfigured<Chain, Graph, Net, Ct, Dump>,
    // Read only by the relay and exit builds; a source node hands the transport no session
    // channels at all.
    #[cfg(all(
        feature = "session-entry",
        any(feature = "relay", feature = "exit", feature = "raw-exit")
    ))]
    session_tx: futures::channel::mpsc::Sender<IncomingSession>,
    #[cfg(all(
        feature = "session-entry",
        any(feature = "relay", feature = "exit", feature = "raw-exit")
    ))]
    admission_tx: Option<hopr_transport::SessionAdmissionSink>,
    processes: AbortableList<HoprLibProcess>,
}

/// Type-erased factory closure producing `T` from a [`BuildCtx`] reference.
type Factory<T> = Box<dyn FnOnce(&BuildCtx) -> T + Send>;
type AsyncFactory<T> = Box<dyn FnOnce(BuildCtx) -> Pin<Box<dyn Future<Output = T> + Send>> + Send>;

/// Context available to factory closures during the build step.
#[derive(Clone)]
pub struct BuildCtx {
    /// Node's on-chain keypair.
    pub chain_key: ChainKeypair,
    /// Node's off-chain (packet) keypair.
    pub packet_key: OffchainKeypair,
    /// Node configuration.
    pub cfg: HoprLibConfig,
    peer_discovery_rx: PeerDiscoveryRx,
    host_multiaddr: Option<hopr_api::Multiaddr>,
    #[cfg(feature = "state-dump")]
    state_dump_sections: Vec<(&'static str, StateDumpSection)>,
}

impl BuildCtx {
    /// The multiaddress the node listens on and announces, resolved once from `cfg.host` when the
    /// node is built, so the listener and the announcement agree.
    pub fn host_multiaddr(&self) -> Result<hopr_api::Multiaddr, HoprLibError> {
        self.host_multiaddr.clone().ok_or(HoprLibError::BuilderError(
            "the host multiaddress is resolved when the node is built",
        ))
    }

    /// Take the peer-discovery receiver. Returns `Some` on the first call, `None` afterwards.
    pub fn take_peer_discovery_rx(
        &self,
    ) -> Option<futures::stream::BoxStream<'static, (hopr_api::PeerId, Vec<hopr_api::Multiaddr>)>> {
        self.peer_discovery_rx.lock().take()
    }
}

// ---------------------------------------------------------------------------
// Type-state builder phases
// ---------------------------------------------------------------------------

/// Initial builder — forces `with_identity` first.
#[derive(Default)]
pub struct HoprBuilder;

impl HoprBuilder {
    /// Sets the node's on-chain and off-chain identity.
    pub fn with_identity(self, chain_key: &ChainKeypair, offchain_key: &OffchainKeypair) -> HoprBuilderWithIdentity {
        HoprBuilderWithIdentity {
            chain_key: chain_key.clone(),
            packet_key: offchain_key.clone(),
        }
    }
}

/// Builder with identity set — forces `with_config` next.
pub struct HoprBuilderWithIdentity {
    chain_key: ChainKeypair,
    packet_key: OffchainKeypair,
}

impl HoprBuilderWithIdentity {
    /// Sets the node configuration and produces the configured builder.
    pub fn with_config(self, cfg: HoprLibConfig) -> HoprBuilderConfigured {
        let (peer_discovery_tx, peer_discovery_rx) =
            bounded_sink_channel::<(hopr_api::PeerId, Vec<hopr_api::Multiaddr>)>(PEER_DISCOVERY_CHANNEL_CAPACITY);
        HoprBuilderConfigured {
            ctx: BuildCtx {
                chain_key: self.chain_key,
                packet_key: self.packet_key,
                cfg,
                peer_discovery_rx: Arc::new(parking_lot::Mutex::new(Some(peer_discovery_rx))),
                host_multiaddr: None,
                #[cfg(feature = "state-dump")]
                state_dump_sections: Vec::new(),
            },
            state_dump_factory: (),
            safe_and_module: None,
            chain_factory: None,
            graph_factory: None,
            network_factory: None,
            ct_factory: None,
            peer_discovery_tx,
        }
    }
}

// ---------------------------------------------------------------------------
// HoprBuilderConfigured — stores factories, no session yet
// ---------------------------------------------------------------------------

/// Configured builder accepting factory closures for components.
///
/// When the `session-exit` feature is enabled, `with_session_exit`
/// must be called before building — it returns a `HoprBuilderWithSession` which
/// has the `build_entry` / `build_relay` / `build_exit` methods.
///
/// When the feature is disabled, `build_entry` / `build_relay` are available directly.
pub struct HoprBuilderConfigured<Chain = (), Graph = (), Net = (), Ct = (), Dump = ()> {
    ctx: BuildCtx,
    state_dump_factory: Dump,
    safe_and_module: Option<(Address, Address)>,
    chain_factory: Option<Factory<Chain>>,
    graph_factory: Option<Factory<Graph>>,
    network_factory: Option<AsyncFactory<Result<(Net, BoxedProcessFn), HoprLibError>>>,
    ct_factory: Option<Factory<Ct>>,
    peer_discovery_tx: CrossfireSink<(hopr_api::PeerId, Vec<hopr_api::Multiaddr>)>,
}

impl<Chain, Graph, Net, Ct, Dump> HoprBuilderConfigured<Chain, Graph, Net, Ct, Dump> {
    /// Installs the embedding application's state reporter factory.
    ///
    /// Configuration is validated before components are constructed. The observer is attached
    /// before transport starts; the reporting task starts after account readiness and is managed
    /// with the node's other tasks. No reporter is installed by default.
    /// The factory may be set before component factories; its bounds are checked when building.
    #[cfg(feature = "state-dump")]
    pub fn with_state_dump<NewDump>(self, factory: NewDump) -> HoprBuilderConfigured<Chain, Graph, Net, Ct, NewDump> {
        HoprBuilderConfigured {
            ctx: self.ctx,
            state_dump_factory: factory,
            safe_and_module: self.safe_and_module,
            chain_factory: self.chain_factory,
            graph_factory: self.graph_factory,
            network_factory: self.network_factory,
            ct_factory: self.ct_factory,
            peer_discovery_tx: self.peer_discovery_tx,
        }
    }

    /// Registers a named state callback for the embedding application's reporter.
    ///
    /// Registration does not invoke `section`. The factory receives the callback and decides when
    /// to read it and how to serialize its value. The callback must not block. `name` identifies its
    /// producer, for example `"strategies"`; it is not a log-level label.
    #[cfg(feature = "state-dump")]
    pub fn with_state_dump_section(
        mut self,
        name: &'static str,
        section: impl Fn() -> SectionValue + Send + Sync + 'static,
    ) -> Self {
        self.ctx.state_dump_sections.push((name, Arc::new(section)));
        self
    }

    /// Sets the node Safe and module addresses.
    pub fn with_safe_module(mut self, safe: &Address, module: &Address) -> Self {
        self.safe_and_module = Some((*safe, *module));
        self
    }

    /// Sets the chain API factory.
    pub fn with_chain_api<NewChain>(
        self,
        f: impl FnOnce(&BuildCtx) -> NewChain + Send + 'static,
    ) -> HoprBuilderConfigured<NewChain, Graph, Net, Ct, Dump> {
        HoprBuilderConfigured {
            ctx: self.ctx,
            state_dump_factory: self.state_dump_factory,
            safe_and_module: self.safe_and_module,
            chain_factory: Some(Box::new(f)),
            graph_factory: self.graph_factory,
            network_factory: self.network_factory,
            ct_factory: self.ct_factory,
            peer_discovery_tx: self.peer_discovery_tx,
        }
    }

    /// Sets the graph factory.
    pub fn with_graph<NewGraph>(
        self,
        f: impl FnOnce(&BuildCtx) -> NewGraph + Send + 'static,
    ) -> HoprBuilderConfigured<Chain, NewGraph, Net, Ct, Dump> {
        HoprBuilderConfigured {
            ctx: self.ctx,
            state_dump_factory: self.state_dump_factory,
            safe_and_module: self.safe_and_module,
            chain_factory: self.chain_factory,
            graph_factory: Some(Box::new(f)),
            network_factory: self.network_factory,
            ct_factory: self.ct_factory,
            peer_discovery_tx: self.peer_discovery_tx,
        }
    }

    /// Sets the network factory. Must resolve to `Ok((Net, BoxedProcessFn))`.
    ///
    /// The factory receives [`BuildCtx`] by value and returns a boxed future,
    /// allowing async network construction without blocking the executor.
    /// Failures are propagated as [`HoprLibError`] during the build step.
    pub fn with_network<NewNet>(
        self,
        f: impl FnOnce(BuildCtx) -> Pin<Box<dyn Future<Output = Result<(NewNet, BoxedProcessFn), HoprLibError>> + Send>>
        + Send
        + 'static,
    ) -> HoprBuilderConfigured<Chain, Graph, NewNet, Ct, Dump> {
        HoprBuilderConfigured {
            ctx: self.ctx,
            state_dump_factory: self.state_dump_factory,
            safe_and_module: self.safe_and_module,
            chain_factory: self.chain_factory,
            graph_factory: self.graph_factory,
            network_factory: Some(Box::new(f)),
            ct_factory: self.ct_factory,
            peer_discovery_tx: self.peer_discovery_tx,
        }
    }

    /// Sets the cover traffic factory.
    pub fn with_cover_traffic<NewCt>(
        self,
        f: impl FnOnce(&BuildCtx) -> NewCt + Send + 'static,
    ) -> HoprBuilderConfigured<Chain, Graph, Net, NewCt, Dump> {
        HoprBuilderConfigured {
            ctx: self.ctx,
            state_dump_factory: self.state_dump_factory,
            safe_and_module: self.safe_and_module,
            chain_factory: self.chain_factory,
            graph_factory: self.graph_factory,
            network_factory: self.network_factory,
            ct_factory: Some(Box::new(f)),
            peer_discovery_tx: self.peer_discovery_tx,
        }
    }

    /// Attaches a session server for handling incoming sessions.
    ///
    /// Eagerly spawns the server task and returns a [`HoprBuilderWithSession`]
    /// that has the `build_entry` / `build_relay` / `build_exit` methods.
    ///
    /// Two tasks are spawned, not one, because the server is consulted at two different points in a
    /// Session's life. `admit` is asked while the peer's request is still being negotiated and no
    /// Session exists yet; `process` is handed the established byte-stream. Sharing one channel
    /// would put a long-lived `process` in front of the admission decisions queued behind it.
    #[cfg(feature = "session-exit")]
    pub fn with_session_exit(
        self,
        // `Sync` on top of what `process` alone needed: the server is now driven from two
        // independent tasks, and `admit` carries a default body, which `async_trait` can only make
        // `Send` by requiring `&Self` to cross threads.
        server: impl hopr_api::node::HoprSessionExit<Session = IncomingSession, Error: std::fmt::Display>
        + Clone
        + Send
        + Sync
        + 'static,
    ) -> HoprBuilderWithSession<Chain, Graph, Net, Ct, Dump> {
        let incoming_session_capacity = self.ctx.cfg.incoming_session_capacity.max(1);

        let (session_tx, session_rx) = futures::channel::mpsc::channel::<IncomingSession>(incoming_session_capacity);

        // Sized like the incoming-session channel: an admission request is in flight only for as
        // long as one Start negotiation, so this bounds concurrent negotiations rather than live
        // Sessions. Overflowing refuses the Session as busy rather than queueing its peer.
        let (admission_tx, admission_rx) = futures::channel::mpsc::channel(incoming_session_capacity);

        let admission_server = server.clone();
        let admission_diag = hopr_utils::runtime::diagnostics::ConcurrentDiagnostics::new(
            "session_admission_for_each_concurrent",
            module_path!(),
            file!(),
            line!(),
        );
        let admission_handle = hopr_utils::spawn_as_abortable_named!(
            "hopr_lib_session_admission",
            admission_rx
                .for_each_concurrent(
                    // The transport releases its admission permit when its own deadline fires, not
                    // when `admit` returns, so this pool needs its own bound or a stalled server
                    // accumulates work without limit.
                    Some(hopr_transport::session::START_SESSION_ADMISSION_CONCURRENCY),
                    move |(request, reply): (_, hopr_transport::SessionAdmissionReply)| {
                        let server = admission_server.clone();
                        let admission_diag = admission_diag.clone();
                        admission_diag.wrap(|| async move {
                            // Concurrently rather than in sequence: the transport gives each request its
                            // own deadline, so one slow decision must not spend another's.
                            let decision = server.admit(request).await.map_err(|error| error.to_string());
                            if reply.send(decision).is_err() {
                                // The transport stopped waiting — its own timeout fired, or the peer
                                // went away. Nothing to do but note it; it already refused the Session.
                                tracing::debug!("session admission decided after the transport stopped waiting");
                            }
                        })
                    }
                )
                .inspect(|_| tracing::warn!(
                    task = %HoprLibProcess::SessionAdmission,
                    "long-running background task finished"
                ))
        );

        tracing::debug!(capacity = incoming_session_capacity, "spawning session server");
        let session_diag = hopr_utils::runtime::diagnostics::ConcurrentDiagnostics::new(
            "session_exit_for_each_concurrent",
            module_path!(),
            file!(),
            line!(),
        );
        let handle = hopr_utils::spawn_as_abortable_named!(
            "hopr_lib_session_exit",
            session_rx
                .for_each_concurrent(None, move |session| {
                    let server = server.clone();
                    let session_diag = session_diag.clone();
                    session_diag.wrap(|| async move {
                        let session_id = *session.session.id();
                        match server.process(session).await {
                            Ok(()) => tracing::debug!(?session_id, "session processed successfully"),
                            Err(error) => {
                                tracing::error!(?session_id, %error, "session processing failed")
                            }
                        }
                    })
                })
                .inspect(|_| tracing::warn!(
                    task = %HoprLibProcess::SessionExit,
                    "long-running background task finished"
                ))
        );

        HoprBuilderWithSession {
            inner: self,
            session_tx,
            admission_tx,
            session_handle: handle,
            admission_handle,
        }
    }
}

// ---------------------------------------------------------------------------
// HoprBuilderWithSession — session server attached, ready to build
// ---------------------------------------------------------------------------

/// Builder with a session server attached. Has `build_entry` / `build_relay` / `build_exit`.
///
/// Only exists when the `session-exit` feature is enabled.
#[cfg(feature = "session-exit")]
pub struct HoprBuilderWithSession<Chain = (), Graph = (), Net = (), Ct = (), Dump = ()> {
    inner: HoprBuilderConfigured<Chain, Graph, Net, Ct, Dump>,
    session_tx: futures::channel::mpsc::Sender<IncomingSession>,
    admission_tx: hopr_transport::SessionAdmissionSink,
    session_handle: hopr_utils::runtime::AbortHandle,
    admission_handle: hopr_utils::runtime::AbortHandle,
}

// ---------------------------------------------------------------------------
// Intermediate pre-build state
// ---------------------------------------------------------------------------

/// The node pieces handed to a role's transport entry point.
///
/// Kept apart from [`PreHopr`] because each role's entry point consumes them, while the assembled
/// object is built from what remains.
type TransportInputs<Net, Ct> = (Ct, Net, BoxedProcessFn);

struct PreHopr<Chain, Graph, Net> {
    chain_id: ChainKeypair,
    transport_id: OffchainKeypair,
    cfg: HoprLibConfig,
    state: Arc<AtomicHoprState>,
    transport_api: HoprTransport<Chain, Graph, Net>,
    chain_api: Chain,

    ticket_event_subscribers: (
        async_broadcast::Sender<TicketEvent>,
        async_broadcast::InactiveReceiver<TicketEvent>,
    ),
    pix_event_subscribers: (
        async_broadcast::Sender<PixEvent>,
        async_broadcast::InactiveReceiver<PixEvent>,
    ),
    processes: AbortableList<HoprLibProcess>,
    // Read only by the relay and exit builds; a source node hands the transport no session
    // channels at all.
    #[cfg(all(
        feature = "session-entry",
        any(feature = "relay", feature = "exit", feature = "raw-exit")
    ))]
    session_tx: futures::channel::mpsc::Sender<IncomingSession>,
    #[cfg(all(
        feature = "session-entry",
        any(feature = "relay", feature = "exit", feature = "raw-exit")
    ))]
    admission_tx: Option<hopr_transport::SessionAdmissionSink>,
}

// ---------------------------------------------------------------------------
// Shared pre_build logic
// ---------------------------------------------------------------------------

/// Drains a HoprSocket reader, discarding all packets and logging throughput every ~60 seconds.
/// Runs until the stream ends (sender side dropped).
async fn drain_incoming_data<S: futures::Stream + Unpin>(mut reader: S) {
    let mut received: u64 = 0;
    let mut last_report = std::time::Instant::now();
    while reader.next().await.is_some() {
        received += 1;
        if last_report.elapsed().as_secs() >= 60 {
            tracing::info!(
                received,
                "incoming-data drain: unrelated packets discarded in last ~1 min"
            );
            received = 0;
            last_report = std::time::Instant::now();
        }
    }
}

#[inline]
fn log_startup(ctx: &BuildCtx) {
    tracing::info!(
        version = constants::APP_VERSION,
        features = env!("ACTIVE_FEATURES"),
        peer = %ctx.packet_key.public().to_peerid_str(),
        chain_addr = %ctx.chain_key.public().to_address(),
        "starting node"
    );
    tracing::debug!(config = ?ctx.cfg, "node configuration");
}

#[inline]
fn log_network_information(
    chain_info: Result<ChainInfo, impl std::fmt::Display>,
    network_min_ticket_price: &HoprBalance,
    network_min_win_prob: &WinningProbability,
) {
    let (network_name, network_chain_id) = match chain_info {
        Ok(info) => (info.hopr_network_name, Some(info.chain_id)),
        Err(error) => {
            tracing::warn!(%error, "could not read the network information");
            (String::new(), None)
        }
    };
    tracing::info!(
        network = network_name,
        chain_id = network_chain_id,
        %network_min_ticket_price,
        %network_min_win_prob,
        "network information"
    );
}

/// Validate configuration, prepare the reporter and assemble components before account readiness.
async fn pre_build_inner<
    Chain,
    Graph,
    Net,
    Ct,
    #[cfg(feature = "state-dump")] Dump: StateDumpFactory<Chain, Graph, Net>,
>(
    parts: BuildParts<Chain, Graph, Net, Ct, Dump>,
) -> Result<(PreHopr<Chain, Graph, Net>, TransportInputs<Net, Ct>), HoprLibError>
where
    Chain: HoprChainApi + Clone + Send + Sync + 'static,
    Graph: HoprGraphApi<HoprNodeId = hopr_api::OffchainPublicKey> + Clone + Send + Sync + 'static,
    <Graph as hopr_api::graph::NetworkGraphTraverse>::Observed:
        hopr_api::graph::traits::EdgeObservableRead + Send + 'static,
    <Graph as hopr_api::graph::NetworkGraphWrite>::Observed: hopr_api::graph::traits::EdgeObservableWrite + Send,
    Net: NetworkView + NetworkStreamControl + Send + Sync + Clone + 'static,
    Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
{
    let BuildParts {
        configured,
        #[cfg(all(
            feature = "session-entry",
            any(feature = "relay", feature = "exit", feature = "raw-exit")
        ))]
        session_tx,
        #[cfg(all(
            feature = "session-entry",
            any(feature = "relay", feature = "exit", feature = "raw-exit")
        ))]
        admission_tx,
        mut processes,
    } = parts;

    let peer_discovery_tx = Some(configured.peer_discovery_tx);
    let mut ctx = configured.ctx;
    // First, so it is in the log even when the configuration or the chain fails below.
    log_startup(&ctx);
    ctx.cfg.validate()?;
    let host_multiaddr: hopr_api::Multiaddr = (&ctx.cfg.host).try_into().map_err(HoprLibError::TransportError)?;
    ctx.host_multiaddr = Some(host_multiaddr.clone());
    #[cfg(feature = "state-dump")]
    let mut state_dump_factory = configured.state_dump_factory;
    #[cfg(feature = "state-dump")]
    state_dump_factory.prepare()?;

    let network_tuning = crate::helpers::NetworkTuningReport::collect();
    tracing::info!(?network_tuning, "OS network tuning specs");
    for recommendation in network_tuning.recommendations() {
        tracing::warn!("{recommendation}");
    }

    let chain_api = (configured
        .chain_factory
        .ok_or(HoprLibError::BuilderError("missing chain factory"))?)(&ctx);
    let graph = (configured
        .graph_factory
        .ok_or(HoprLibError::BuilderError("missing graph factory"))?)(&ctx);
    let (network, network_process) =
        (configured
            .network_factory
            .ok_or(HoprLibError::BuilderError("missing network factory"))?)(ctx.clone())
        .await?;
    let cover_traffic = (configured
        .ct_factory
        .ok_or(HoprLibError::BuilderError("missing cover traffic factory"))?)(&ctx);

    let (chain_id, transport_id) = (ctx.chain_key.clone(), ctx.packet_key.clone());

    #[cfg(feature = "state-dump")]
    let state_dump = state_dump_factory.create(
        chain_api.clone(),
        graph.clone(),
        network.clone(),
        ctx.cfg.safe_module.safe_address,
        ctx.state_dump_sections,
    );
    #[cfg(feature = "state-dump")]
    let transport_observer = state_dump.as_ref().and_then(|reporter| reporter.observer.clone());

    let transport_api = HoprTransport::new(
        (&chain_id, &transport_id),
        chain_api.clone(),
        graph.clone(),
        vec![host_multiaddr],
        ctx.cfg.protocol.clone(),
    )
    .map_err(HoprLibError::TransportError)?;
    #[cfg(feature = "state-dump")]
    let transport_api = match transport_observer {
        Some(observer) => transport_api.with_observer(observer),
        None => transport_api,
    };

    #[cfg(all(feature = "telemetry", not(test)))]
    {
        use hopr_api::types::primitive::traits::AsUnixTimestamp;
        METRIC_PROCESS_START_TIME.set(std::time::SystemTime::now().as_unix_timestamp().as_secs_f64());
        METRIC_HOPR_LIB_VERSION.set(
            &[const_format::formatcp!("{}", constants::APP_VERSION)],
            const_format::formatcp!(
                "{}.{}",
                env!("CARGO_PKG_VERSION_MAJOR"),
                env!("CARGO_PKG_VERSION_MINOR")
            )
            .parse()
            .unwrap_or(0.0),
        );
    }

    let (mut new_tickets_tx, new_tickets_rx) = async_broadcast::broadcast(2048);
    new_tickets_tx.set_await_active(false);
    new_tickets_tx.set_overflow(true);

    let (mut ssa_tx, ssa_rx) = async_broadcast::broadcast(2048);
    ssa_tx.set_await_active(false);
    ssa_tx.set_overflow(true);

    let me_onchain = chain_id.public().to_address();

    #[cfg(feature = "testing")]
    tracing::warn!("!! FOR TESTING ONLY !! Node is running with some safety checks disabled!");

    tracing::info!(
        address = %me_onchain,
        minimum_balance = %*SUGGESTED_NATIVE_BALANCE,
        "node is not started, please fund this node",
    );

    tracing::info!(
        suggested_minimum_balance = %*SUGGESTED_NATIVE_BALANCE,
        "node about to start, checking for funds",
    );
    let funding_timeout = Duration::from_hours(1);
    crate::helpers::wait_for_balance(*MIN_NATIVE_BALANCE, funding_timeout, me_onchain, &chain_api)
        .await
        .map_err(|_| {
            HoprLibError::InsufficientFunds(format!(
                "failed to fund the node within {} seconds",
                funding_timeout.as_secs()
            ))
        })?;

    tracing::info!("starting HOPR node...");
    let balance: hopr_api::types::primitive::prelude::XDaiBalance =
        chain_api.balance(me_onchain).await.map_err(HoprLibError::chain)?;
    let minimum_balance = *constants::MIN_NATIVE_BALANCE;

    tracing::info!(address = %me_onchain, %balance, %minimum_balance, "node information");

    if balance.le(&minimum_balance) {
        return Err(HoprLibError::InsufficientFunds(
            "cannot start the node without a sufficiently funded wallet".into(),
        ));
    }

    #[cfg(debug_assertions)]
    let skip_protocol_checks = ctx.cfg.disable_protocol_checks;
    #[cfg(not(debug_assertions))]
    let skip_protocol_checks = false;

    let network_min_ticket_price = chain_api.minimum_ticket_price().await.map_err(HoprLibError::chain)?;
    let configured_ticket_price = ctx.cfg.protocol.packet.codec.outgoing_ticket_price;
    if !skip_protocol_checks && configured_ticket_price.is_some_and(|c| c < network_min_ticket_price) {
        return Err(HoprLibError::GeneralError(format!(
            "configured outgoing ticket price < network minimum: {configured_ticket_price:?} < \
             {network_min_ticket_price}"
        )));
    }

    let network_min_win_prob = chain_api
        .minimum_incoming_ticket_win_prob()
        .await
        .map_err(HoprLibError::chain)?;
    let configured_win_prob = ctx.cfg.protocol.packet.codec.outgoing_win_prob;

    if !skip_protocol_checks && configured_win_prob.is_some_and(|c| c.approx_cmp(&network_min_win_prob).is_lt()) {
        return Err(HoprLibError::GeneralError(format!(
            "configured outgoing win probability < network minimum: {configured_win_prob:?} < {network_min_win_prob}"
        )));
    }

    // The network the node joined, with the minimums it enforces: what a log reader needs to judge
    // ticket problems. Best effort, because the checks above have already passed.
    log_network_information(
        chain_api.chain_info().await,
        &network_min_ticket_price,
        &network_min_win_prob,
    );

    let safe_addr = ctx.cfg.safe_module.safe_address;
    if me_onchain == safe_addr {
        return Err(HoprLibError::GeneralError(
            "cannot use self as staking safe address".into(),
        ));
    }

    tracing::info!(%safe_addr, "registering safe with this node");
    match chain_api.register_safe(&safe_addr).await {
        Ok(awaiter) => {
            awaiter.await.map_err(|error| {
                tracing::error!(%safe_addr, %error, "safe registration failed");
                HoprLibError::chain(error)
            })?;
            tracing::info!(%safe_addr, "safe successfully registered with this node");
        }
        Err(SafeRegistrationError::AlreadyRegistered(registered_safe)) => {
            if registered_safe == safe_addr {
                tracing::info!(%safe_addr, "this safe is already registered with this node");
            } else {
                tracing::error!(%safe_addr, %registered_safe, "node registered with different safe");
                return Err(HoprLibError::GeneralError("node registered with different safe".into()));
            }
        }
        Err(error) => {
            tracing::error!(%safe_addr, %error, "safe registration failed");
            return Err(HoprLibError::chain(error));
        }
    }

    let multiaddresses_to_announce = if ctx.cfg.publish {
        transport_api.announceable_multiaddresses()
    } else {
        Vec::new()
    };

    multiaddresses_to_announce
        .iter()
        .filter(|a| !is_public_address(a))
        .for_each(|multi_addr| tracing::warn!(?multi_addr, "announcing private multiaddress"));

    // Preflight for the on-chain announcement
    if ctx.cfg.publish {
        let key_binding_fee = chain_api.key_binding_fee().await.map_err(HoprLibError::chain)?;
        if !key_binding_fee.is_zero() {
            let safe_hopr_balance: hopr_api::types::primitive::prelude::HoprBalance =
                chain_api.balance(safe_addr).await.map_err(HoprLibError::chain)?;
            // The key-binding is a persistent on-chain state: if this node was already bound in a
            // previous run, the fee has already been paid and we can announce even if the safe has
            // since been drained below the fee. Hence we only wait for funds when the safe is
            // underfunded *and* the node is not yet key-bound.
            if safe_hopr_balance < key_binding_fee
                && chain_api
                    .await_key_binding(transport_id.public(), Duration::from_secs(1))
                    .await
                    .is_err()
            {
                tracing::warn!(
                    %safe_addr,
                    safe_balance = %safe_hopr_balance,
                    required = %key_binding_fee,
                    "the safe does not hold enough wxHOPR to pay the node announcement (key-binding) fee, waiting for \
                     it to be funded before announcing the node",
                );
                let announce_timeout = Duration::from_hours(1);
                crate::helpers::wait_for_balance(key_binding_fee, announce_timeout, safe_addr, &chain_api)
                    .await
                    .map_err(|_| {
                        HoprLibError::InsufficientFunds(format!(
                            "the safe {safe_addr} did not hold enough wxHOPR (needs at least {key_binding_fee}) to \
                             announce the node on chain within {} seconds; fund the safe with wxHOPR and restart the \
                             node",
                            announce_timeout.as_secs()
                        ))
                    })?;
            }
        }
    }

    let chain_api_clone = chain_api.clone();
    let me_offchain = *transport_id.public();
    let node_ready = spawn(async move {
        chain_api_clone
            .await_key_binding(&me_offchain, NODE_READY_TIMEOUT)
            .await
    });

    tracing::info!(?multiaddresses_to_announce, "announcing node on chain");
    match chain_api.announce(&multiaddresses_to_announce, &transport_id).await {
        Ok(awaiter) => {
            awaiter.await.map_err(|error| {
                tracing::error!(
                    ?multiaddresses_to_announce,
                    %error,
                    "node announcement failed; this is commonly caused by the safe not holding enough wxHOPR to pay \
                     the key-binding fee",
                );
                HoprLibError::chain(error)
            })?;
            tracing::info!(?multiaddresses_to_announce, "node announced successfully");
        }
        Err(AnnouncementError::AlreadyAnnounced) => {
            tracing::info!("node already announced on chain");
        }
        Err(error) => {
            tracing::error!(%error, "failed to transmit node announcement");
            return Err(HoprLibError::chain(error));
        }
    }

    let this_node_account = node_ready
        .await
        .map_err(HoprLibError::other)?
        .map_err(HoprLibError::chain)?;
    if this_node_account.chain_addr != me_onchain || this_node_account.safe_address.is_none_or(|a| a != safe_addr) {
        tracing::error!(%this_node_account, "account key-binding mismatch");
        return Err(HoprLibError::GeneralError("account key-binding mismatch".into()));
    }

    tracing::info!(%this_node_account, "node account is ready");

    // Network → graph event wiring (subscribe before transport starts)
    {
        let network_events = network.subscribe_network_events();
        let graph_updater = graph.clone();
        let health = transport_api.relayer_health();
        let net = network.clone();
        spawn(async move {
            network_events
                .for_each(|event| {
                    let graph_updater = graph_updater.clone();
                    let health = health.clone();
                    let net = net.clone();
                    async move {
                        let (peer_id, connected) = match event {
                            hopr_api::network::NetworkEvent::PeerConnected(p) => (p, true),
                            hopr_api::network::NetworkEvent::PeerDisconnected(p) => (p, false),
                        };
                        if let Some(opk) = hopr_transport::peer_id_mapper().map_id_to_public(&peer_id) {
                            graph_updater.record_edge(hopr_api::graph::MeasurableEdge::<
                                hopr_transport::NeighborTelemetry,
                                hopr_transport::PathTelemetry,
                            >::ConnectionStatus {
                                peer: opk,
                                connected,
                            });

                            // Only the position next to us depends on our own connection; the next
                            // telemetry flush re-plans around it.
                            if connected || !net.is_connected(&peer_id) {
                                health.set_neighbour_connected(opk, connected);
                            }
                        } else {
                            tracing::error!(%peer_id, "no packet key for the peer id, cannot update the graph");
                        }
                    }
                })
                .await;
        });
    }

    // Chain → graph event wiring
    {
        let chain_events = chain_api
            .subscribe_with_state_sync([StateSyncOptions::PublicAccounts, StateSyncOptions::OpenedChannels])
            .map_err(HoprLibError::chain)?;

        let graph_updater = graph.clone();
        let chain_reader = chain_api.clone();

        let own_chain_addr = me_onchain;
        let own_packet_key = *transport_id.public();

        let ticket_price = Arc::new(parking_lot::RwLock::new(
            chain_reader.minimum_ticket_price().await.unwrap_or_default(),
        ));
        let win_probability = Arc::new(parking_lot::RwLock::new(
            chain_reader
                .minimum_incoming_ticket_win_prob()
                .await
                .unwrap_or_default(),
        ));

        let proc = chain_wiring::process_chain_events(
            chain_reader,
            graph_updater,
            transport_api.surb_store().clone(),
            chain_events,
            own_chain_addr,
            own_packet_key,
            ticket_price,
            win_probability,
            peer_discovery_tx,
        )
        .inspect(|_| {
            tracing::warn!(
                task = "chain-to-graph event wiring",
                "long-running background task finished"
            )
        });
        processes.insert(HoprLibProcess::ChannelEvents, hopr_utils::spawn_as_abortable!(proc));
    }

    #[cfg(feature = "state-dump")]
    if let Some(reporter) = state_dump {
        processes.insert(
            HoprLibProcess::StateDump,
            hopr_utils::spawn_as_abortable!(reporter.process),
        );
    }

    Ok((
        PreHopr {
            chain_id,
            transport_id,
            cfg: ctx.cfg,
            state: Arc::new(AtomicHoprState::new(HoprState::Uninitialized)),
            transport_api,
            chain_api,
            ticket_event_subscribers: (new_tickets_tx, new_tickets_rx.deactivate()),
            pix_event_subscribers: (ssa_tx, ssa_rx.deactivate()),
            processes,
            #[cfg(all(
                feature = "session-entry",
                any(feature = "relay", feature = "exit", feature = "raw-exit")
            ))]
            session_tx,
            #[cfg(all(
                feature = "session-entry",
                any(feature = "relay", feature = "exit", feature = "raw-exit")
            ))]
            admission_tx,
        },
        (cover_traffic, network, network_process),
    ))
}

// ---------------------------------------------------------------------------
// Build methods — shared via macro so the two builder shapes carry the same set
// ---------------------------------------------------------------------------

/// Turns the built parts of a node into the [`Hopr`] object shared by every entity.
///
/// The entities differ only in which transport entry point ran and which ticket manager they
/// carry, so the object assembly, the state transition and the startup line live here once.
fn into_hopr<Chain, Graph, Net, TMgr>(
    pre: PreHopr<Chain, Graph, Net>,
    processes: AbortableList<HoprLibProcess>,
    ticket_manager: TMgr,
    started_log: &str,
) -> Hopr<Chain, Graph, Net, TMgr> {
    let hopr = Hopr {
        chain_id: NodeOnchainIdentity {
            node_address: pre.chain_id.public().to_address(),
            safe_address: pre.cfg.safe_module.safe_address,
            module_address: pre.cfg.safe_module.module_address,
        },
        cfg: pre.cfg,
        state: pre.state.clone(),
        ticket_event_subscribers: pre.ticket_event_subscribers,
        pix_event_subscribers: pre.pix_event_subscribers,
        transport_id: pre.transport_id,
        transport_api: pre.transport_api,
        chain_api: pre.chain_api,
        processes,
        ticket_manager,
    };

    hopr.state
        .store(HoprState::Running, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        id = %hopr.transport_id.public().to_peerid_str(),
        hopr_lib_version = constants::APP_VERSION,
        "{}",
        started_log
    );

    hopr
}

macro_rules! impl_build_methods {
    () => {
        /// Body of the source-node build.
        ///
        /// Shared, not duplicated: the entity is one role, so there is one body and one log line.
        #[cfg(feature = "entry")]
        async fn build_source<TFact>(
            self,
            ticket_factory: TFact,
            starting_log: &str,
            started_log: &str,
        ) -> Result<Hopr<Chain, Graph, Net, ()>, HoprLibError>
        where
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            let (mut pre, (cover_traffic, network, network_process)) = pre_build_inner(self.into_parts()).await?;

            tracing::info!("{}", starting_log);
            let (socket, transport_processes) = pre
                .transport_api
                .run_entry(
                    cover_traffic,
                    network,
                    network_process,
                    ticket_factory,
                    Some(BroadcastSenderSink(pre.pix_event_subscribers.0.clone())),
                )
                .await?;

            // Drain unrelated packets to avoid missing blackhole
            spawn(drain_incoming_data(socket.reader()));

            let mut processes = std::mem::take(&mut pre.processes);
            processes.flat_map_extend_from(transport_processes, HoprLibProcess::Transport);

            Ok(into_hopr(pre, processes, (), started_log))
        }

        /// Builds an edge (source) [`Hopr`] node.
        ///
        /// The edge entity runs the transport's Entry role: it does not process tickets, has no
        /// ticket manager state, and accepts no incoming sessions.
        #[cfg(feature = "entry")]
        pub async fn build_entry<TFact>(
            self,
            ticket_factory: TFact,
        ) -> Result<Hopr<Chain, Graph, Net, ()>, HoprLibError>
        where
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            self.build_source(
                ticket_factory,
                "starting transport for edge node",
                "EDGE NODE STARTED AND RUNNING",
            )
            .await
        }

        /// Builds a relay [`Hopr`] node: ticket processing and forwarding, no PIX.
        #[cfg(feature = "relay")]
        pub async fn build_relay<TMgr, TFact>(
            self,
            ticket_manager: TMgr,
            ticket_factory: TFact,
        ) -> Result<Hopr<Chain, Graph, Net, TMgr>, HoprLibError>
        where
            TMgr: TicketManagement + Clone + Send + Sync + 'static,
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            self.build_ticketing(ticket_manager, ticket_factory, false, "RELAY NODE STARTED AND RUNNING")
                .await
        }

        /// Builds an exit [`Hopr`] node: a relay that also terminates Sessions and resolves PIX shares.
        #[cfg(feature = "exit")]
        pub async fn build_exit<TMgr, TFact>(
            self,
            ticket_manager: TMgr,
            ticket_factory: TFact,
        ) -> Result<Hopr<Chain, Graph, Net, TMgr>, HoprLibError>
        where
            TMgr: TicketManagement + Clone + Send + Sync + 'static,
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            self.build_ticketing(ticket_manager, ticket_factory, true, "EXIT NODE STARTED AND RUNNING")
                .await
        }

        /// Builds a non-relaying exit [`Hopr`] node: terminates Sessions and resolves PIX shares but
        /// processes no tickets, so it has no ticket manager. A test target, not an entity.
        #[cfg(feature = "raw-exit")]
        pub async fn build_raw_exit<TFact>(
            self,
            ticket_factory: TFact,
        ) -> Result<Hopr<Chain, Graph, Net, ()>, HoprLibError>
        where
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            let (mut pre, (cover_traffic, network, network_process)) = pre_build_inner(self.into_parts()).await?;

            tracing::info!("starting transport for raw exit node");
            #[cfg(feature = "session-entry")]
            let (session_tx, admission_tx) = (Some(pre.session_tx.clone()), pre.admission_tx.clone());
            #[cfg(not(feature = "session-entry"))]
            let (session_tx, admission_tx) = (None, None);
            let (socket, transport_processes) = pre
                .transport_api
                .run_exit::<TFact, Ct, _>(
                    cover_traffic,
                    network,
                    network_process,
                    ticket_factory,
                    Some(BroadcastSenderSink(pre.pix_event_subscribers.0.clone())),
                    session_tx,
                    admission_tx,
                )
                .await?;

            // Drain unrelated packets to avoid missing blackhole
            spawn(drain_incoming_data(socket.reader()));

            let mut processes = std::mem::take(&mut pre.processes);
            processes.flat_map_extend_from(transport_processes, HoprLibProcess::Transport);

            Ok(into_hopr(pre, processes, (), "RAW EXIT NODE STARTED AND RUNNING"))
        }

        /// Body of the relay and the exit build; `with_pix` is what separates them.
        #[cfg(feature = "relay")]
        async fn build_ticketing<TMgr, TFact>(
            self,
            ticket_manager: TMgr,
            ticket_factory: TFact,
            with_pix: bool,
            started_log: &str,
        ) -> Result<Hopr<Chain, Graph, Net, TMgr>, HoprLibError>
        where
            TMgr: TicketManagement + Clone + Send + Sync + 'static,
            TFact: TicketFactory + Clone + Send + Sync + 'static,
        {
            let (mut pre, (cover_traffic, network, network_process)) = pre_build_inner(self.into_parts()).await?;
            let mut processes = std::mem::take(&mut pre.processes);

            tracing::info!("starting ticket events processor");
            let (tickets_tx, tickets_rx) = bounded_sink_channel::<TicketEvent>(8192);

            // Need to use DropAbortable, so that the receiver is dropped when aborted and no new items can be sent by the senders.
            let (tickets_rx_stream, tickets_handle) = hopr_utils::runtime::DropAbortable::new(tickets_rx);

            processes.insert(HoprLibProcess::TicketEvents, tickets_handle);
            let new_ticket_tx = pre.ticket_event_subscribers.0.clone();
            let tmgr_clone = ticket_manager.clone();
            // The transport's decoder and ticket processor reserve unacknowledged ticket values in this ledger;
            // this task releases a winner's value once the ticket is in the manager queue.
            let unacked_value_ledger = Arc::new(hopr_transport::UnackedValueLedger::new(
                pre.cfg.protocol.packet.ack_processor.unack_ticket_timeout,
            ));
            let ledger_for_events = unacked_value_ledger.clone();
            spawn(
                hopr_utils::runtime::diagnostics::instrument(
                    tickets_rx_stream
                    .for_each(move |event| {
                        if let TicketEvent::WinningTicket(ticket) = &event {
                            let key = (
                                *ticket.ticket.verified_issuer(),
                                ticket.verified_ticket().channel_epoch,
                                ticket.verified_ticket().index,
                            );
                            insert_then_release(&ledger_for_events, key, ticket.verified_ticket().amount, || {
                                tmgr_clone.insert_incoming_ticket(**ticket).map(|_| ())
                            });
                        }
                        match new_ticket_tx.try_broadcast(event) {
                            // No subscriber is listening right now, so there is nothing to deliver to
                            Ok(_) | Err(async_broadcast::TrySendError::Inactive(_)) => {}
                            Err(error) => tracing::error!(%error, "failed to broadcast ticket event"),
                        }
                        futures::future::ready(())
                    })
                    .inspect(|_| {
                        tracing::warn!(task = %HoprLibProcess::TicketEvents, "long-running background task finished")
                    }),
                    "hopr_lib_ticket_events",
                    module_path!(),
                    file!(),
                    line!(),
                ),
            );

            {
                let chain_for_neglect = pre.chain_api.clone();
                let tmgr_for_neglect = ticket_manager.clone();
                let events = pre.chain_api.subscribe().map_err(HoprLibError::chain)?;
                let (neglect_handle, neglect_reg) = hopr_utils::runtime::AbortHandle::new_pair();
                let neglect_task = futures::stream::Abortable::new(
                    events.filter_map(move |event| {
                        futures::future::ready(match event {
                            ChainEvent::ChannelClosed(ch) => Some(ch),
                            _ => None,
                        })
                    }),
                    neglect_reg,
                )
                .for_each(move |closed_channel| {
                    let chain = chain_for_neglect.clone();
                    let tmgr = tmgr_for_neglect.clone();
                    async move {
                        match closed_channel.direction(chain.me()) {
                            Some(ChannelDirection::Incoming) => {
                                match tmgr.neglect_tickets(closed_channel.get_id(), None) {
                                    Ok(neglected) if !neglected.is_empty() => {
                                        tracing::warn!(
                                            num_neglected = neglected.len(),
                                            %closed_channel,
                                            "tickets on incoming closed channel were neglected"
                                        );
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        tracing::error!(
                                            %error, %closed_channel,
                                            "failed to neglect tickets on closed channel"
                                        );
                                    }
                                }
                            }
                            Some(ChannelDirection::Outgoing) => {}
                            _ => {}
                        }
                    }
                })
                .inspect(|_| {
                    tracing::warn!(
                        task = %HoprLibProcess::ChannelClosureNeglect,
                        "channel closure ticket neglect task finished"
                    );
                });
                spawn(hopr_utils::runtime::diagnostics::instrument(
                    neglect_task,
                    "hopr_lib_channel_closure_neglect",
                    module_path!(),
                    file!(),
                    line!(),
                ));
                processes.insert(HoprLibProcess::ChannelClosureNeglect, neglect_handle);
            }

            tracing::info!(with_pix, "starting transport for relay node");
            // Only the exit entity carries the PIX share resolution, so a pure relay has no sink to give.
            #[cfg(feature = "exit")]
            let exit_ack_share = with_pix.then(|| BroadcastSenderSink(pre.pix_event_subscribers.0.clone()));
            #[cfg(not(feature = "exit"))]
            let exit_ack_share: Option<BroadcastSenderSink<PixEvent>> = {
                let _ = with_pix;
                None
            };
            #[cfg(feature = "session-entry")]
            let (session_tx, admission_tx) = (Some(pre.session_tx.clone()), pre.admission_tx.clone());
            // Without the session stack a relay admits no Sessions, so there is nothing to hand over.
            #[cfg(not(feature = "session-entry"))]
            let (session_tx, admission_tx) = (None, None);
            let (socket, transport_processes) = pre
                .transport_api
                .run_relay(
                    cover_traffic,
                    network,
                    network_process,
                    tickets_tx,
                    unacked_value_ledger,
                    ticket_factory,
                    exit_ack_share,
                    session_tx,
                    admission_tx,
                )
                .await?;
            // Drain unrelated packets to avoid missing blackhole
            spawn(drain_incoming_data(socket.reader()));
            processes.flat_map_extend_from(transport_processes, HoprLibProcess::Transport);

            let hopr = into_hopr(pre, processes, ticket_manager, started_log);

            #[cfg(all(feature = "telemetry", not(test)))]
            METRIC_HOPR_NODE_INFO.set(
                &[
                    &hopr.transport_id.public().to_peerid_str(),
                    &hopr.chain_id.node_address.to_string(),
                    &hopr.chain_id.safe_address.to_string(),
                    &hopr.chain_id.module_address.to_string(),
                ],
                1.0,
            );

            Ok(hopr)
        }
    };
}

// Generate the two session-exit variants with a real reporter bound when enabled,
// and specialize both directly to `()` when disabled. There is no placeholder trait.
macro_rules! impl_node_builders {
    ([$($dump:tt)*], [$($dump_arg:tt)*]) => {
        // When session-exit is ON: build methods only on HoprBuilderWithSession
        #[cfg(feature = "session-exit")]
        impl<Chain, Graph, Net, Ct $($dump)*> HoprBuilderWithSession<Chain, Graph, Net, Ct, Dump>
        where
            Chain: HoprChainApi + Clone + Send + Sync + 'static,
            Graph: HoprGraphApi<HoprNodeId = hopr_api::OffchainPublicKey> + Clone + Send + Sync + 'static,
            <Graph as hopr_api::graph::NetworkGraphTraverse>::Observed:
                hopr_api::graph::traits::EdgeObservableRead + Send + 'static,
            <Graph as hopr_api::graph::NetworkGraphWrite>::Observed: hopr_api::graph::traits::EdgeObservableWrite + Send,
            Net: NetworkView + NetworkStreamControl + Send + Sync + Clone + 'static,
            Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        {
            impl_build_methods!();

            fn into_parts(self) -> BuildParts<Chain, Graph, Net, Ct $($dump_arg)*> {
                let mut processes = AbortableList::<HoprLibProcess>::default();
                processes.insert(HoprLibProcess::SessionExit, self.session_handle);
                processes.insert(HoprLibProcess::SessionAdmission, self.admission_handle);
                BuildParts {
                    configured: self.inner,
                    #[cfg(all(
                        feature = "session-entry",
                        any(feature = "relay", feature = "exit", feature = "raw-exit")
                    ))]
                    session_tx: self.session_tx,
                    #[cfg(all(
                        feature = "session-entry",
                        any(feature = "relay", feature = "exit", feature = "raw-exit")
                    ))]
                    admission_tx: Some(self.admission_tx),
                    processes,
                }
            }
        }

        // When session-exit is OFF: build methods directly on HoprBuilderConfigured
        #[cfg(not(feature = "session-exit"))]
        impl<Chain, Graph, Net, Ct $($dump)*> HoprBuilderConfigured<Chain, Graph, Net, Ct, Dump>
        where
            Chain: HoprChainApi + Clone + Send + Sync + 'static,
            Graph: HoprGraphApi<HoprNodeId = hopr_api::OffchainPublicKey> + Clone + Send + Sync + 'static,
            <Graph as hopr_api::graph::NetworkGraphTraverse>::Observed:
                hopr_api::graph::traits::EdgeObservableRead + Send + 'static,
            <Graph as hopr_api::graph::NetworkGraphWrite>::Observed: hopr_api::graph::traits::EdgeObservableWrite + Send,
            Net: NetworkView + NetworkStreamControl + Send + Sync + Clone + 'static,
            Ct: ProbingTrafficGeneration + CoverTrafficGeneration + Send + Sync + 'static,
        {
            impl_build_methods!();

            fn into_parts(self) -> BuildParts<Chain, Graph, Net, Ct $($dump_arg)*> {
                BuildParts {
                    configured: self,
                    // No session server was attached, so nothing can ever arrive on this channel. The
                    // receiver is dropped here, which the transport treats as "no incoming Sessions".
                    #[cfg(all(
                        feature = "session-entry",
                        any(feature = "relay", feature = "exit", feature = "raw-exit")
                    ))]
                    session_tx: {
                        let (tx, _rx) = futures::channel::mpsc::channel::<IncomingSession>(1);
                        tx
                    },
                    #[cfg(all(
                        feature = "session-entry",
                        any(feature = "relay", feature = "exit", feature = "raw-exit")
                    ))]
                    admission_tx: None,
                    processes: AbortableList::<HoprLibProcess>::default(),
                }
            }
        }

    };
}
#[cfg(feature = "state-dump")]
impl_node_builders!([, Dump: StateDumpFactory<Chain, Graph, Net>], [, Dump]);
#[cfg(not(feature = "state-dump"))]
impl_node_builders!([], []);

/// Queues a winning ticket via `insert`, then releases its reserved value whether the insert succeeded or failed.
///
/// The ticket manager subtracts a queued ticket from the channel stake itself, so keeping the reservation as well
/// would count the ticket twice; a failed insert is never queued.
fn insert_then_release<E: std::fmt::Display>(
    ledger: &hopr_transport::UnackedValueLedger,
    (issuer, epoch, index): (hopr_api::types::primitive::prelude::Address, u32, u64),
    face_amount: hopr_api::types::primitive::prelude::HoprBalance,
    insert: impl FnOnce() -> Result<(), E>,
) {
    if let Err(error) = insert() {
        tracing::error!(%error, "failed to insert incoming ticket");
    }
    ledger.hand_over(&issuer, epoch, index, face_amount);
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use anyhow::Context;

    use super::*;

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<parking_lot::Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs(log: impl FnOnce()) -> anyhow::Result<String> {
        let mut buffer = LogBuffer::default();
        let writer = buffer.clone();
        let subscriber = test_log::tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, log);
        buffer.flush().context("flush captured logs")?;
        String::from_utf8(buffer.0.lock().clone()).context("logs should be UTF-8")
    }

    #[cfg(feature = "state-dump")]
    #[test]
    /// Register sections without collecting them, preserving names and shared callback state.
    fn state_dump_sections_are_lazy_and_keep_their_names_and_shared_state() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let builder = HoprBuilder
            .with_identity(&ChainKeypair::random(), &OffchainKeypair::random())
            .with_config(HoprLibConfig::default())
            .with_state_dump_section(
                "strategies",
                move || serde_json::json!({ "calls": observed.fetch_add(1, Ordering::Relaxed) }),
            )
            .with_state_dump_section("health", || serde_json::json!({ "ready": true }));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "registering a section must not collect it"
        );
        let sections = &builder.ctx.state_dump_sections;
        assert_eq!(
            sections.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["strategies", "health"]
        );
        let section = sections[0].1.clone();
        assert_eq!(section(), serde_json::json!({ "calls": 0 }));
        assert_eq!(sections[0].1(), serde_json::json!({ "calls": 1 }));
        assert_eq!(sections[1].1(), serde_json::json!({ "ready": true }));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[test]
    fn startup_logs_build_and_identity_separately_from_configuration() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let packet_key = OffchainKeypair::random();
        let builder = HoprBuilder
            .with_identity(&chain_key, &packet_key)
            .with_config(HoprLibConfig::default());

        let logs = capture_logs(|| log_startup(&builder.ctx))?;
        let lines: Vec<_> = logs.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("INFO"));
        assert!(lines[0].contains("starting node"));
        assert!(lines[0].contains(&format!("version=\"{}\"", constants::APP_VERSION)));
        assert!(lines[0].contains(&format!("features=\"{}\"", env!("ACTIVE_FEATURES"))));
        assert!(lines[0].contains(&format!("peer={}", packet_key.public().to_peerid_str())));
        assert!(lines[0].contains(&format!("chain_addr={}", chain_key.public().to_address())));
        assert!(!lines[0].contains("config="));
        assert!(!lines[0].contains("peer_addr="));
        assert!(lines[1].contains("DEBUG"));
        assert!(lines[1].contains("node configuration"));
        assert!(lines[1].contains(&format!("config={:?}", builder.ctx.cfg)));
        Ok(())
    }

    // The setting under test is the relay's, so the test needs the relay entity compiled in.
    #[cfg(all(feature = "testing", feature = "relay"))]
    #[test]
    /// Keep the startup record available even when configuration validation fails.
    fn startup_is_logged_before_invalid_configuration_is_rejected() -> anyhow::Result<()> {
        type TestBuilder = HoprBuilderConfigured<
            Arc<hopr_chain_connector::HoprBlockchainSafeConnector<hopr_chain_connector::blokli_client::BlokliClient>>,
            hopr_network_graph::SharedChannelGraph,
            hopr_transport_p2p::HoprNetwork,
            hopr_ct_full_network::FullNetworkDiscovery<hopr_network_graph::SharedChannelGraph>,
        >;

        let builder = HoprBuilder
            .with_identity(&ChainKeypair::random(), &OffchainKeypair::random())
            .with_config(HoprLibConfig {
                out_index_sync_period: Duration::ZERO,
                ..Default::default()
            });
        // No component factory may be required or invoked before configuration validation.
        let configured = TestBuilder {
            ctx: builder.ctx,
            state_dump_factory: (),
            safe_and_module: None,
            chain_factory: None,
            graph_factory: None,
            network_factory: None,
            ct_factory: None,
            peer_discovery_tx: builder.peer_discovery_tx,
        };
        let logs = capture_logs(|| {
            let result = futures::executor::block_on(pre_build_inner(BuildParts {
                configured,
                session_tx: {
                    let (tx, _rx) = futures::channel::mpsc::channel(1);
                    tx
                },
                admission_tx: None,
                processes: AbortableList::default(),
            }));
            assert!(matches!(
                result,
                Err(HoprLibError::ConfigurationError(errors))
                    if errors.field_errors().contains_key("out_index_sync_period")
            ));
        })?;
        assert!(logs.contains("starting node"));
        assert!(logs.contains("node configuration"));
        Ok(())
    }

    #[cfg(all(feature = "testing", feature = "state-dump"))]
    #[rstest::rstest]
    #[case::valid(true)]
    #[case::invalid(false)]
    /// The builder delegates configuration policy to the supplied reporter before building components.
    fn state_dump_factory_validation_precedes_component_construction(#[case] valid: bool) -> anyhow::Result<()> {
        use crate::testing::wiring::tests::ReporterProbe;

        type TestBuilder = HoprBuilderConfigured<
            crate::testing::TestingConnector,
            hopr_network_graph::SharedChannelGraph,
            hopr_transport_p2p::HoprNetwork,
            hopr_ct_full_network::FullNetworkDiscovery<hopr_network_graph::SharedChannelGraph>,
        >;
        let builder = HoprBuilder
            .with_identity(&ChainKeypair::random(), &OffchainKeypair::random())
            .with_config(HoprLibConfig::default());
        let configured = TestBuilder {
            ctx: builder.ctx,
            state_dump_factory: (),
            safe_and_module: None,
            chain_factory: None,
            graph_factory: None,
            network_factory: None,
            ct_factory: None,
            peer_discovery_tx: builder.peer_discovery_tx,
        }
        .with_state_dump(ReporterProbe::new(valid, false, None).0);
        let error = futures::executor::block_on(pre_build_inner(BuildParts {
            configured,
            session_tx: {
                let (tx, _rx) = futures::channel::mpsc::channel(1);
                tx
            },
            admission_tx: None,
            processes: AbortableList::default(),
        }))
        .err()
        .context("startup should stop before constructing components")?;
        if valid {
            assert!(
                matches!(error, HoprLibError::BuilderError("missing chain factory")),
                "{error}"
            );
        } else {
            assert!(
                matches!(error, HoprLibError::GeneralError(message) if message == "invalid reporter configuration")
            );
        }
        Ok(())
    }

    #[rstest::rstest]
    #[case::available(true)]
    #[case::unavailable(false)]
    fn network_logs_preserve_ticket_minimums_when_chain_info_is_unavailable(
        #[case] available: bool,
    ) -> anyhow::Result<()> {
        let chain_info = if available {
            Ok(ChainInfo {
                chain_id: 100,
                hopr_network_name: "dufour".into(),
                contract_addresses: Default::default(),
            })
        } else {
            Err("RPC unavailable")
        };
        let price = HoprBalance::from(42u64);
        let probability = WinningProbability::ALWAYS;
        let logs = capture_logs(|| log_network_information(chain_info, &price, &probability))?;
        let lines: Vec<_> = logs.lines().collect();
        let information = lines.last().context("network information should always be logged")?;
        assert!(information.contains("INFO"));
        assert!(information.contains("network information"));
        assert!(information.contains(&format!("network_min_ticket_price={price}")));
        assert!(information.contains(&format!("network_min_win_prob={probability}")));
        if available {
            assert_eq!(lines.len(), 1);
            assert!(information.contains("network=\"dufour\""));
            assert!(information.contains("chain_id=100"));
        } else {
            assert_eq!(lines.len(), 2);
            assert!(lines[0].contains("WARN"));
            assert!(lines[0].contains("could not read the network information"));
            assert!(lines[0].contains("error=RPC unavailable"));
            assert!(information.contains("network=\"\""));
            assert!(!information.contains("chain_id="));
        }
        Ok(())
    }
    #[cfg(feature = "state-dump")]
    #[test]
    /// Preserve registered sections as component setters change the builder types.
    fn state_dump_sections_survive_component_factory_changes() {
        let configured = HoprBuilder
            .with_identity(&ChainKeypair::random(), &OffchainKeypair::random())
            .with_config(HoprLibConfig::default())
            .with_state_dump_section("before", || serde_json::json!("first"))
            .with_chain_api(|_| 1_u8)
            .with_graph(|_| "graph")
            .with_cover_traffic(|_| ())
            .with_state_dump_section("after", || serde_json::json!("second"));
        let sections = configured.ctx.state_dump_sections;
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].0, "before");
        assert_eq!(sections[1].0, "after");
        assert_eq!(sections[0].1(), serde_json::json!("first"));
        assert_eq!(sections[1].1(), serde_json::json!("second"));
    }

    #[test]
    fn a_winning_ticket_is_released_only_after_its_queue_insert() {
        use hopr_api::types::primitive::prelude::{Address, HoprBalance};

        for outcome in [Ok(()), Err("queue full")] {
            let ledger = hopr_transport::UnackedValueLedger::new(Duration::from_secs(60));
            let issuer = Address::from([1u8; 20]);
            let value = HoprBalance::from(40_u32);
            ledger
                .try_reserve(
                    &issuer,
                    1,
                    7,
                    value,
                    value,
                    HoprBalance::from(100_u32),
                    HoprBalance::zero(),
                )
                .unwrap();

            insert_then_release(&ledger, (issuer, 1, 7), value, || {
                assert_eq!(value, ledger.reserved(&issuer), "still reserved while being queued");
                outcome
            });

            assert_eq!(
                HoprBalance::zero(),
                ledger.reserved(&issuer),
                "released after the insert"
            );
            assert_eq!(value, ledger.handoff_mark(&issuer), "the handoff is counted");
        }
    }
}
