/// Integration tests for `HoprTransport` using lightweight in-memory test doubles.
///
/// These tests exercise construction, pre-run behavior, address filtering, and
/// utility functions without requiring a real database or chain connector.
mod stubs;

use std::str::FromStr;

use anyhow::Context;
use hex_literal::hex;
use hopr_api::types::crypto::prelude::{ChainKeypair, Keypair, OffchainKeypair};
use hopr_network_graph::ChannelGraph;
use hopr_transport::{HoprProtocolConfig, HoprTransport, Multiaddr, PeerId, peer_id_to_public_key};

use crate::stubs::StubNet;

lazy_static::lazy_static! {
    static ref PEER_KEYS: Vec<(OffchainKeypair, ChainKeypair)> = [
        (hex!("492057cf93e99b31d2a85bc5e98a9c3aa0021feec52c227cc8170e8f7d047775"),
         hex!("4db3ac225fdcc7e20bf887cd90bbd62dc6bd41ce8ba5c23cc9ae0bf56e20d056")),
        (hex!("5bf21ea8cccd69aa784346b07bf79c84dac606e00eecaa68bf8c31aff397b1ca"),
         hex!("1d40c69c179528bbdf49c2254e93400b485f47d7d2fa84aae280af5a31c1918b")),
        (hex!("3477d7de923ba3a7d5d72a7d6c43fd78395453532d03b2a1e2b9a7cc9b61bafa"),
         hex!("99facd2cd33664d65826ad220920a6b356e31d18c1ce1734303b70a962664d71")),
    ]
    .iter()
    .map(|(off_priv, chain_priv)| {
        (
            OffchainKeypair::from_secret(off_priv).expect("keypair"),
            ChainKeypair::from_secret(chain_priv).expect("keypair"),
        )
    })
    .collect();
}

type TestTransport = HoprTransport<stubs::StubChain, ChannelGraph, StubNet>;

fn create_stubbed_transport(peer_index: usize) -> anyhow::Result<TestTransport> {
    create_stubbed_transport_with_addrs(peer_index, vec![])
}

fn create_stubbed_transport_with_addrs(
    peer_index: usize,
    my_multiaddresses: Vec<Multiaddr>,
) -> anyhow::Result<TestTransport> {
    create_stubbed_transport_with_cfg(peer_index, my_multiaddresses, HoprProtocolConfig::default())
}

fn create_stubbed_transport_with_cfg(
    peer_index: usize,
    my_multiaddresses: Vec<Multiaddr>,
    cfg: HoprProtocolConfig,
) -> anyhow::Result<TestTransport> {
    let (offchain, chain_kp) = &PEER_KEYS[peer_index];
    let graph = ChannelGraph::new(*offchain.public());
    let chain = stubs::StubChain::new(offchain, chain_kp);

    Ok(HoprTransport::new(
        (chain_kp, offchain),
        chain,
        graph,
        my_multiaddresses,
        cfg,
    )?)
}

#[tokio::test]
async fn an_observer_does_not_invent_events_before_transport_runs() -> anyhow::Result<()> {
    use std::sync::Arc;

    let (offchain, chain_key) = &PEER_KEYS[0];
    let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed = events.clone();
    let transport = TestTransport::new(
        (chain_key, offchain),
        stubs::StubChain::new(offchain, chain_key),
        ChannelGraph::new(*offchain.public()),
        Vec::new(),
        HoprProtocolConfig::default(),
    )?
    .with_observer(Arc::new(move |event| observed.lock().push(event)));
    assert!(transport.listening_multiaddresses().await.is_empty());
    assert!(transport.ping(PEER_KEYS[1].0.public()).await.is_err());
    assert!(
        events.lock().is_empty(),
        "an unavailable transport must not report probe or routing outcomes"
    );
    Ok(())
}

#[tokio::test]
async fn network_view_is_empty_and_its_event_stream_closes_before_startup() -> anyhow::Result<()> {
    use futures::StreamExt;
    use hopr_api::network::{Health, traits::NetworkView};

    let transport = create_stubbed_transport(0)?;
    let peer = PeerId::from(*PEER_KEYS[1].0.public());
    assert!(NetworkView::listening_as(&transport).is_empty());
    assert!(NetworkView::multiaddress_of(&transport, &peer).is_none());
    assert!(NetworkView::discovered_peers(&transport).is_empty());
    assert!(NetworkView::connected_peers(&transport).is_empty());
    assert!(!NetworkView::is_connected(&transport, &peer));
    assert_eq!(NetworkView::health(&transport), Health::Red);
    let mut events = Box::pin(NetworkView::subscribe_network_events(&transport));
    assert!(
        events.next().await.is_none(),
        "an unstarted transport must not leave subscribers waiting"
    );
    Ok(())
}

// --- Construction tests ---

#[tokio::test]
async fn transport_constructs_with_default_config() -> anyhow::Result<()> {
    let _transport = create_stubbed_transport(0)?;
    Ok(())
}

#[tokio::test]
async fn transport_constructs_for_all_peers() -> anyhow::Result<()> {
    for i in 0..PEER_KEYS.len() {
        create_stubbed_transport(i)?;
    }
    Ok(())
}

#[tokio::test]
async fn transport_constructs_with_multiaddresses() -> anyhow::Result<()> {
    let addrs = vec![
        Multiaddr::from_str("/ip4/1.2.3.4/tcp/9000")?,
        Multiaddr::from_str("/ip4/10.0.0.1/tcp/9001")?,
    ];
    let _transport = create_stubbed_transport_with_addrs(0, addrs)?;
    Ok(())
}

/// The constructor is a validation boundary, not just an assembly step.
///
/// `HoprTransport::new` is public. The shared node builder validates before every one of its build
/// methods reaches it, but a direct caller does not, and `run_inner` validates only the `pix` field
/// — which cannot see `validate_pix_supervision_pairing`, a schema-level rule on the whole
/// `HoprProtocolConfig`. Without validation here such a caller gets a node that fails at Session
/// establishment instead of at construction.
///
/// `max_recovery_idle` below the reconstructor's acknowledgement window is the cheapest way to state
/// a conflict that no single field can catch: each half is individually valid.
#[tokio::test]
async fn transport_rejects_a_config_whose_pix_deadlines_conflict() -> anyhow::Result<()> {
    let mut cfg = HoprProtocolConfig::default();
    cfg.incoming_session_pix_config.supervision.max_recovery_idle = cfg.pix.reconstructor.max_ack_await_time / 2;

    let error = create_stubbed_transport_with_cfg(0, vec![], cfg)
        .err()
        .context("a supervisor deadline inside the reconstructor's ack window must be rejected")?
        .to_string();
    assert!(
        error.contains("invalid protocol configuration"),
        "the constructor must report the configuration as invalid, got: {error}"
    );
    Ok(())
}

// --- Pre-run behavior tests ---

#[tokio::test]
async fn local_multiaddresses_returns_configured_before_run() -> anyhow::Result<()> {
    let addrs = vec![Multiaddr::from_str("/ip4/1.2.3.4/tcp/9000")?];
    let transport = create_stubbed_transport_with_addrs(0, addrs)?;

    let local = transport.local_multiaddresses();
    assert_eq!(local.len(), 1);
    insta::assert_yaml_snapshot!(local.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    Ok(())
}

#[tokio::test]
async fn listening_multiaddresses_empty_before_run() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    let addrs = transport.listening_multiaddresses().await;
    assert!(addrs.is_empty());
    Ok(())
}

#[tokio::test]
async fn network_health_red_before_run() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    let health = transport.network_health().await;
    insta::assert_yaml_snapshot!(format!("{health:?}"));
    Ok(())
}

#[tokio::test]
async fn network_connected_peers_errors_before_run() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    assert!(transport.network_connected_peers().await.is_err());
    Ok(())
}

#[tokio::test]
async fn ping_errors_before_run() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    assert!(transport.ping(PEER_KEYS[1].0.public()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn ping_to_self_rejected() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    let err = transport
        .ping(PEER_KEYS[0].0.public())
        .await
        .err()
        .context("pinging self should fail")?;
    let msg = format!("{err}");
    assert!(msg.contains("self"), "error should mention self: {msg}");
    Ok(())
}

#[tokio::test]
async fn network_observed_multiaddresses_empty_before_run() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    let addrs = transport.network_observed_multiaddresses(PEER_KEYS[1].0.public()).await;
    assert!(addrs.is_empty());
    Ok(())
}

#[tokio::test]
async fn network_peer_observations_none_for_unknown_peer() -> anyhow::Result<()> {
    let transport = create_stubbed_transport(0)?;
    assert!(transport.network_peer_observations(PEER_KEYS[1].0.public()).is_none());
    Ok(())
}

// --- Address filtering tests ---

#[tokio::test]
async fn announceable_filters_out_private_addresses() -> anyhow::Result<()> {
    let addrs = vec![
        Multiaddr::from_str("/ip4/1.2.3.4/tcp/9000")?,
        Multiaddr::from_str("/ip4/192.168.1.1/tcp/9001")?,
    ];
    let transport = create_stubbed_transport_with_addrs(0, addrs)?;

    let announceable = transport.announceable_multiaddresses();
    for addr in &announceable {
        let s = addr.to_string();
        assert!(!s.contains("192.168"), "private address leaked: {s}");
    }
    Ok(())
}

#[tokio::test]
async fn announceable_includes_private_when_configured() -> anyhow::Result<()> {
    let addrs = vec![Multiaddr::from_str("/ip4/192.168.1.1/tcp/9001")?];
    let mut cfg = HoprProtocolConfig::default();
    cfg.transport.announce_local_addresses = true;

    let transport = create_stubbed_transport_with_cfg(0, addrs, cfg)?;

    let announceable = transport.announceable_multiaddresses();
    assert!(!announceable.is_empty(), "private should be included");
    Ok(())
}

#[tokio::test]
async fn announceable_multiaddresses_snapshot() -> anyhow::Result<()> {
    let addrs = vec![
        Multiaddr::from_str("/ip4/1.2.3.4/tcp/9000")?,
        Multiaddr::from_str("/dns4/example.com/tcp/443")?,
    ];
    let transport = create_stubbed_transport_with_addrs(0, addrs)?;

    let announceable: Vec<String> = transport
        .announceable_multiaddresses()
        .iter()
        .map(|a| a.to_string())
        .collect();
    insta::assert_yaml_snapshot!(announceable);
    Ok(())
}

// --- peer_id_to_public_key utility ---

#[test]
fn peer_id_converts_to_public_key() -> anyhow::Result<()> {
    let peer_id = PeerId::from(*PEER_KEYS[0].0.public());
    let key = peer_id_to_public_key(&peer_id)?;
    assert_eq!(key, *PEER_KEYS[0].0.public());
    Ok(())
}

#[test]
fn peer_id_conversion_is_repeatable() -> anyhow::Result<()> {
    let peer_id = PeerId::from(*PEER_KEYS[1].0.public());
    let k1 = peer_id_to_public_key(&peer_id)?;
    let k2 = peer_id_to_public_key(&peer_id)?;
    assert_eq!(k1, k2);
    Ok(())
}

#[test]
fn peer_id_without_a_packet_key_is_an_error() {
    assert!(peer_id_to_public_key(&PeerId::random()).is_err());
}

// --- HoprTransportProcess display ---

#[test]
fn transport_process_display_names_are_stable() {
    use hopr_transport::{HoprTransportProcess, protocol::PacketPipelineProcesses};

    let names: Vec<String> = vec![
        HoprTransportProcess::Medium.to_string(),
        HoprTransportProcess::Pipeline(PacketPipelineProcesses::MsgIn).to_string(),
        HoprTransportProcess::Pipeline(PacketPipelineProcesses::MsgOut).to_string(),
        HoprTransportProcess::Pipeline(PacketPipelineProcesses::AckIn).to_string(),
        HoprTransportProcess::Pipeline(PacketPipelineProcesses::AckOut).to_string(),
        HoprTransportProcess::SessionsManagement(0).to_string(),
        HoprTransportProcess::OutgoingIndexSync.to_string(),
    ];
    insta::assert_yaml_snapshot!(names);
}

// --- MixerConfig defaults ---

#[test]
fn mixer_config_default_values_snapshot() {
    let cfg = hopr_transport_mixer::config::MixerConfig::default();
    insta::assert_yaml_snapshot!(cfg);
}

// --- Probing ---

/// A non-relaying Entry must keep emitting the loopback probes its traffic generator produces:
/// path quality for intermediate relay edges depends on them.
struct LoopingProbeGenerator {
    me: hopr_api::types::internal::NodeId,
    intermediates: Vec<hopr_api::types::internal::NodeId>,
    relay: hopr_api::types::internal::NodeId,
    path_id: [u64; 5],
    loopbacks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    neighbors: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl hopr_api::ct::ProbingTrafficGeneration for LoopingProbeGenerator {
    fn build(&self) -> futures::stream::BoxStream<'static, hopr_api::ct::ProbeRouting> {
        use futures::StreamExt;
        use hopr_api::types::crypto_random::Randomizable as _;

        let loopback = hopr_api::ct::ProbeRouting::Looping((
            hopr_api::types::internal::routing::DestinationRouting::Forward {
                destination: Box::new(self.me),
                pseudonym: Some(hopr_api::types::internal::prelude::HoprPseudonym::random()),
                forward_options: hopr_api::types::internal::routing::RoutingOptions::IntermediatePath(
                    self.intermediates
                        .clone()
                        .try_into()
                        .expect("two intermediate hops are valid"),
                ),
                return_options: None,
            },
            self.path_id,
        ));
        let neighbor =
            hopr_api::ct::ProbeRouting::Neighbor(hopr_api::types::internal::routing::DestinationRouting::Forward {
                destination: Box::new(self.relay),
                pseudonym: Some(hopr_api::types::internal::prelude::HoprPseudonym::random()),
                forward_options: hopr_api::types::internal::routing::RoutingOptions::Hops(0.try_into().unwrap()),
                return_options: Some(hopr_api::types::internal::routing::RoutingOptions::Hops(
                    0.try_into().unwrap(),
                )),
            });

        let loopbacks = self.loopbacks.clone();
        let neighbors = self.neighbors.clone();
        futures::stream::iter([loopback, neighbor])
            .map(move |route| {
                match &route {
                    hopr_api::ct::ProbeRouting::Looping(_) => {
                        loopbacks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    hopr_api::ct::ProbeRouting::Neighbor(_) => {
                        neighbors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                route
            })
            .chain(futures::stream::pending())
            .boxed()
    }
}

impl hopr_api::ct::CoverTrafficGeneration for LoopingProbeGenerator {
    fn build(&self) -> futures::stream::BoxStream<'static, hopr_api::types::internal::routing::DestinationRouting> {
        use futures::StreamExt;
        futures::stream::pending().boxed()
    }
}

#[tokio::test]
async fn entry_node_pulls_and_emits_loopback_probes() -> anyhow::Result<()> {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use hopr_api::graph::{
        NetworkGraphView, NetworkGraphWrite,
        traits::{EdgeLinkObservable, EdgeObservableRead},
    };

    let (offchain, chain_key) = &PEER_KEYS[0];
    let me = *offchain.public();
    let relay = *PEER_KEYS[1].0.public();
    let exit_like = *PEER_KEYS[2].0.public();

    let graph = ChannelGraph::new(me);
    graph.add_node(relay);
    graph.add_node(exit_like);
    graph.add_edge(&me, &relay)?;
    graph.add_edge(&relay, &exit_like)?;
    graph.add_edge(&exit_like, &me)?;

    let mut path_id = [0u64; 5];
    path_id[0] = graph.path_slot(&me).context("self slot")?;
    path_id[1] = graph.path_slot(&relay).context("relay slot")?;
    path_id[2] = graph.path_slot(&exit_like).context("second relay slot")?;
    path_id[3] = graph.path_slot(&me).context("self slot")?;

    let loopbacks = Arc::new(AtomicUsize::new(0));
    let neighbors = Arc::new(AtomicUsize::new(0));
    let generator = LoopingProbeGenerator {
        me: hopr_api::types::internal::NodeId::Offchain(me),
        intermediates: vec![
            hopr_api::types::internal::NodeId::Offchain(relay),
            hopr_api::types::internal::NodeId::Offchain(exit_like),
        ],
        relay: hopr_api::types::internal::NodeId::Offchain(relay),
        path_id,
        loopbacks: loopbacks.clone(),
        neighbors: neighbors.clone(),
    };

    let mut cfg = HoprProtocolConfig::default();
    cfg.probe.timeout = Duration::from_millis(200);
    cfg.probe.pace = Duration::from_millis(10);
    let transport = HoprTransport::new(
        (chain_key, offchain),
        stubs::StubChain::new(offchain, chain_key),
        graph.clone(),
        Vec::new(),
        cfg,
    )?;

    let ticket_factory = Arc::new(hopr_ticket_manager::HoprTicketFactory::new(
        hopr_ticket_manager::MemoryStore::default(),
    ));
    let (socket, processes) = transport
        .run_entry(
            generator,
            StubNet,
            Box::new(|| Box::pin(futures::future::pending())),
            ticket_factory,
            None::<futures::channel::mpsc::UnboundedSender<hopr_api::node::PixEvent>>,
        )
        .await?;

    // The loopback is emitted and registered; without a reply it records its timeout on the
    // relay-to-relay edge of the loop, the edge dead_last_hop-style learning scores.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let observed = loop {
        if graph
            .edge(&relay, &exit_like)
            .and_then(|obs| obs.intermediate_qos().and_then(|q| q.average_probe_rate()))
            .is_some()
        {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert!(
        observed,
        "a non-relaying Entry must emit loopback probes; none reached the probe timeout path"
    );
    assert_eq!(
        loopbacks.load(Ordering::SeqCst),
        1,
        "the loopback probe must be pulled from the generator"
    );
    assert_eq!(
        neighbors.load(Ordering::SeqCst),
        1,
        "neighbor probes must still be generated alongside loopbacks"
    );

    processes.abort_all();
    drop(socket);
    Ok(())
}
