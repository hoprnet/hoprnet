//! Non-relaying pipelines must refuse forwarded packets instead of relaying them and paying the next hop.
//!
//! Four nodes A -> E -> R -> X are wired with the production `HoprPacketPipelineBuilder`. Only E's
//! terminal changes between the control (`build_for_relay`) and the non-relaying cases
//! (`build_for_entry`, `build_for_exit`).

use std::{collections::HashMap, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use hopr_api::{
    chain::*,
    node::TicketEvent,
    types::{
        crypto::prelude::*,
        internal::{prelude::*, routing::ResolvedTransportRouting},
        primitive::prelude::*,
    },
};
use hopr_chain_connector::create_trustful_hopr_blokli_connector;
use hopr_crypto_packet::{HoprPixSpec, HoprSurb};
use hopr_protocol_app::prelude::*;
use hopr_protocol_hopr::{HoprCodecConfig, MIN_TRACKED_PACKETS, MemorySurbStore, ReplayFilterConfig, SurbStoreConfig};
use hopr_protocol_pix::{SsaGeneratorConfig, SsaShareGenerator};
use hopr_ticket_manager::{HoprTicketFactory, RedbStore};
use hopr_transport_mixer::config::MixerConfig;
use libp2p::PeerId;

use crate::{
    config::HoprPacketPipelineConfig,
    pipeline::HoprPacketPipelineBuilder,
    protocol::NodeType,
    testing::harness::{
        CHAIN_DATA, CHANNELS, PEERS, PEERS_CHAIN, WireChannels, emulate_channel_communication, make_outgoing_packets,
        random_packets_of_count, resolve_mock_path,
    },
};

#[derive(Debug)]
struct Observed {
    /// The packet arrived at X, i.e. E forwarded it.
    delivered_to_x: bool,
    /// Redeemable (winning, acknowledged) tickets E got for relaying: (issuer, amount).
    redeemable_at_e: Vec<(Address, HoprBalance)>,
    /// Redeemable tickets R got: (issuer, amount). The issuer E means E paid R from its own channel.
    redeemable_at_r: Vec<(Address, HoprBalance)>,
    /// Number of ticket indices E used on its own channel E->R.
    e_outgoing_indices_used: u64,
}

async fn run(e_role: NodeType) -> anyhow::Result<Observed> {
    let mut wire_channels: HashMap<PeerId, WireChannels> = HashMap::new();
    let mut api_send = Vec::new();
    let mut api_recv = Vec::new();
    let mut ticket_rx = Vec::new();
    let mut factories = Vec::new();
    let mut processes = Vec::new();

    for i in 0..4 {
        let (tickets_tx, tickets_rx) = futures::channel::mpsc::unbounded::<TicketEvent>();
        let (wire_in_tx, wire_in_rx) = futures::channel::mpsc::unbounded::<(PeerId, Bytes)>();
        let (mixer_tx, mixer_rx) = hopr_transport_mixer::channel::<(PeerId, Bytes)>(MixerConfig::default());
        let (api_send_tx, api_send_rx) =
            futures::channel::mpsc::unbounded::<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>();
        let (api_recv_tx, api_recv_rx) = futures::channel::mpsc::unbounded::<(HoprPseudonym, ApplicationDataIn)>();

        let mut connector = create_trustful_hopr_blokli_connector(
            &PEERS_CHAIN[i],
            Default::default(),
            CHAIN_DATA.clone().build_static_client(),
            Default::default(),
        )
        .await?;
        connector.connect().await?;
        let connector = Arc::new(connector);
        let channels_dst = connector.domain_separators().await?.channel;

        let cfg = HoprPacketPipelineConfig {
            codec: HoprCodecConfig {
                outgoing_ticket_price: Some("0.1 wxHOPR".parse().unwrap()),
                min_incoming_ticket_price: None,
                outgoing_win_prob: Some(WinningProbability::ALWAYS),
                replay_filter: ReplayFilterConfig {
                    max_tracked_packets: MIN_TRACKED_PACKETS,
                    shards: ReplayFilterConfig::default().shards,
                },
            },
            ..Default::default()
        };

        let ticket_factory = Arc::new(HoprTicketFactory::new(RedbStore::new_temp()?));

        let builder = HoprPacketPipelineBuilder::new()
            .identity((&PEERS_CHAIN[i], &PEERS[i]))
            .transport((mixer_tx, wire_in_rx))
            .api((api_recv_tx, api_send_rx))
            .surb_store(MemorySurbStore::new(SurbStoreConfig::default()))
            .chain_api(connector.clone())
            .ticket_factory(ticket_factory.clone())
            .ssa_generator(Arc::new(SsaShareGenerator::<HoprPixSpec>::new(
                SsaGeneratorConfig::default(),
            )))
            .channels_dst(channels_dst)
            .with_config(cfg);

        // Only node E (index 1) changes its terminal; the other nodes are relays.
        let procs = if i == 1 {
            match e_role {
                NodeType::Relay => builder.with_ticket_events(tickets_tx).build_for_relay(),
                NodeType::Entry => {
                    drop(tickets_tx);
                    builder.build_for_entry()
                }
                NodeType::Exit => {
                    drop(tickets_tx);
                    builder.build_for_exit()
                }
            }
        } else {
            builder.with_ticket_events(tickets_tx).build_for_relay()
        };

        let peer_id = crate::peer_id_mapper().map_key_to_id(PEERS[i].public()).unwrap();
        wire_channels.insert(peer_id, (wire_in_tx, mixer_rx));
        api_send.push(api_send_tx);
        api_recv.push(api_recv_rx);
        ticket_rx.push(tickets_rx);
        factories.push(ticket_factory);
        processes.push(procs);
    }

    let comm = tokio::task::spawn(emulate_channel_communication(wire_channels));

    // A -> E -> R -> X
    let path = resolve_mock_path(
        PEERS_CHAIN[0].public().to_address(),
        PEERS_CHAIN[1..4].iter().map(|k| k.public().to_address()).collect(),
    )
    .await?;
    let msgs = random_packets_of_count(1);
    for m in make_outgoing_packets(&msgs, path) {
        api_send[0].send(m).await?;
    }

    let delivered_to_x = tokio::time::timeout(Duration::from_secs(5), api_recv[3].next())
        .await
        .ok()
        .flatten()
        .is_some();

    // Give the acknowledgements time to travel back (they are batched) and the tickets time to resolve.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let mut drain = |i: usize| {
        let mut out = Vec::new();
        while let Ok(ev) = ticket_rx[i].try_recv() {
            if let TicketEvent::WinningTicket(t) = ev {
                out.push((*t.ticket.verified_issuer(), t.verified_ticket().amount));
            }
        }
        out
    };
    let redeemable_at_e = drain(1);
    let redeemable_at_r = drain(2);

    // The next free index on E's own channel E->R tells how many tickets E has issued on it (it started at 0).
    let e_outgoing_indices_used = factories[1].next_outgoing_ticket_index(&CHANNELS[1]);

    comm.abort();
    drop(processes);

    Ok(Observed {
        delivered_to_x,
        redeemable_at_e,
        redeemable_at_r,
        e_outgoing_indices_used,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_relaying_pipelines_must_not_relay_and_pay() -> anyhow::Result<()> {
    let a = PEERS_CHAIN[0].public().to_address();
    let e = PEERS_CHAIN[1].public().to_address();

    // Control: E is a relay. It forwards, pays R one ticket and holds one redeemable ticket from A.
    let control = run(NodeType::Relay).await?;
    assert!(control.delivered_to_x, "control: relay E must forward");
    assert_eq!(
        control.e_outgoing_indices_used, 1,
        "control: relay E issues one ticket to R"
    );
    assert_eq!(
        control.redeemable_at_e.len(),
        1,
        "control: relay E holds one redeemable ticket"
    );
    assert_eq!(control.redeemable_at_e[0].0, a, "control: E's ticket is issued by A");
    assert_eq!(
        control.redeemable_at_r.len(),
        1,
        "control: R holds one redeemable ticket"
    );
    assert_eq!(control.redeemable_at_r[0].0, e, "control: R's ticket is issued by E");

    for role in [NodeType::Entry, NodeType::Exit] {
        let non_relay = run(role).await?;

        // A node that "never relays packets and does not process tickets" must refuse the forwarded packet,
        // issuing no ticket on its own channel and paying nothing.
        assert!(!non_relay.delivered_to_x, "{role:?} node relayed a foreign packet");
        assert_eq!(
            non_relay.e_outgoing_indices_used, 0,
            "{role:?} node issued a ticket from its own channel for a foreign packet"
        );
        assert!(
            non_relay.redeemable_at_r.iter().all(|(issuer, _)| *issuer != e),
            "the next relay holds a redeemable ticket issued by the {role:?} node"
        );
    }
    Ok(())
}
