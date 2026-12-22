mod common;

use std::time::Duration;

use anyhow::Context;
use common::{
    PEERS, PEERS_CHAIN, emulate_channel_communication, inject_raw_wire, make_outgoing_packets, peer_setup_for_with_cfg,
    random_packets_of_count, resolve_mock_path,
};
use futures::{SinkExt, StreamExt};
use futures_time::future::FutureExt;
use hopr_api::{
    PeerId,
    node::TicketEvent,
    types::{crypto::prelude::*, crypto_random::random_integer},
};
use hopr_crypto_packet::prelude::HoprPacket;
use hopr_transport::protocol::{
    AcknowledgementPipelineConfig, PacketPipelineConfig, PipelineEngine, TileMemoryProfile, TilePipelineConfig,
};
use rstest::rstest;
use serial_test::serial;

const TIMEOUT: Duration = Duration::from_secs(20);

fn tile_cfg(
    decode_tiles: Option<usize>,
    encode_tiles: Option<usize>,
    memory_profile: TileMemoryProfile,
) -> PacketPipelineConfig {
    PacketPipelineConfig {
        engine: PipelineEngine::Tile(TilePipelineConfig {
            decode_tiles,
            encode_tiles,
            memory_profile,
            pin_cores: false,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Real multi-hop SPHINX relaying through 3 and 5 peers using `PipelineEngine::Tile`, verifying
/// full payload delivery and winning ticket acknowledgement on every intermediate relay.
#[rstest]
#[case::three_peers(3, 5)]
#[case::five_peers(5, 5)]
#[serial]
#[test_log::test(tokio::test)]
async fn tile_engine_relays_and_acknowledges_tickets_across_n_peers(
    #[case] peer_count: usize,
    #[case] packet_count: usize,
) -> anyhow::Result<()> {
    let mut test_msgs = random_packets_of_count(packet_count);
    let cfg = tile_cfg(Some(1), Some(1), TileMemoryProfile::Edge);

    let (wire_apis, mut apis, ticket_channels, processes) = peer_setup_for_with_cfg(peer_count, cfg)
        .await
        .context("failed to setup tile peers")?;

    let packet_path = resolve_mock_path(
        PEERS_CHAIN[0].public().to_address(),
        PEERS_CHAIN[1..peer_count]
            .iter()
            .map(|key| key.public().to_address())
            .collect(),
    )
    .await?;

    tokio::task::spawn(emulate_channel_communication(wire_apis));

    let out_msgs = make_outgoing_packets(&test_msgs, packet_path);
    apis[0].0.send_all(&mut futures::stream::iter(out_msgs).map(Ok)).await?;

    let recv_packets = apis[peer_count - 1]
        .1
        .by_ref()
        .take(packet_count)
        .map(|(_, data)| data.data)
        .collect::<Vec<_>>()
        .timeout(futures_time::time::Duration::from(TIMEOUT))
        .await
        .context("timed out waiting for relayed packets on tile engine")?;

    assert_eq!(recv_packets.len(), packet_count);
    let mut recv_sorted = recv_packets;
    recv_sorted.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    test_msgs.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    assert_eq!(recv_sorted, test_msgs);

    // Every intermediate relay must receive `packet_count` winning tickets after acknowledgements return.
    for (idx, mut ticket_rx) in ticket_channels.into_iter().enumerate().skip(1).take(peer_count - 2) {
        let mut winning = 0usize;
        while winning < packet_count {
            let evt = ticket_rx
                .next()
                .timeout(futures_time::time::Duration::from(TIMEOUT))
                .await
                .with_context(|| format!("relay {idx} timed out waiting for winning ticket {winning}"))?
                .with_context(|| format!("relay {idx} ticket channel closed early"))?;
            if matches!(evt, TicketEvent::WinningTicket(_)) {
                winning += 1;
            }
        }
        assert_eq!(winning, packet_count, "relay {idx} missing winning tickets");
    }

    processes.abort_all();
    Ok(())
}

/// Parallel `DecodeTile` and `EncodeTile` workers deliver all 20 packets with zero loss across
/// real multi-hop SPHINX mixing.
#[serial]
#[test_log::test(tokio::test)]
async fn tile_engine_delivers_all_packets_with_parallel_tiles() -> anyhow::Result<()> {
    let packet_count = 20;
    let mut packets = random_packets_of_count(packet_count);
    let cfg = tile_cfg(Some(2), Some(2), TileMemoryProfile::Relay);

    let (wire_apis, mut apis, _ticket_channels, processes) = peer_setup_for_with_cfg(3, cfg).await?;

    let path = resolve_mock_path(
        PEERS_CHAIN[0].public().to_address(),
        PEERS_CHAIN[1..3].iter().map(|k| k.public().to_address()).collect(),
    )
    .await?;

    tokio::task::spawn(emulate_channel_communication(wire_apis));

    let out_msgs = make_outgoing_packets(&packets, path);
    apis[0].0.send_all(&mut futures::stream::iter(out_msgs).map(Ok)).await?;

    let mut received = apis[2]
        .1
        .by_ref()
        .take(packet_count)
        .map(|(_, data)| data.data)
        .collect::<Vec<_>>()
        .timeout(futures_time::time::Duration::from(TIMEOUT))
        .await
        .context("timed out waiting for parallel tile packets")?;

    // Order may differ because `peer_setup_for_with_cfg` inserts a HOPR mixer on wire output.
    received.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    packets.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    assert_eq!(received, packets);
    processes.abort_all();
    Ok(())
}

/// Random and truncated wire payloads are dropped cleanly without panicking or disrupting valid
/// SPHINX packets relayed through the same node.
#[serial]
#[test_log::test(tokio::test)]
async fn tile_engine_drops_adversarial_wire_input_and_delivers_healthy_packets() -> anyhow::Result<()> {
    let cfg = tile_cfg(Some(1), Some(1), TileMemoryProfile::Edge);
    let (wire_apis, mut apis, mut ticket_channels, processes) = peer_setup_for_with_cfg(3, cfg).await?;

    let relay_id = PeerId::from(*PEERS[1].public());
    let sender_id = PeerId::from(*PEERS[0].public());
    let relay_wire_tx = wire_apis[&relay_id].0.clone();

    tokio::task::spawn(emulate_channel_communication(wire_apis));

    for _ in 0..20 {
        let len = random_integer(16u64, Some(512u64)) as usize;
        let garbage: Vec<u8> = (0..len).map(|_| random_integer(0u64, Some(255u64)) as u8).collect();
        inject_raw_wire(&relay_wire_tx, sender_id, garbage)?;
    }
    // Also inject a full-size zeroed invalid frame and an oversized frame (> 4096 B).
    inject_raw_wire(&relay_wire_tx, sender_id, vec![0u8; HoprPacket::SIZE])?;
    inject_raw_wire(&relay_wire_tx, sender_id, vec![0xAAu8; 5000])?;

    let mut packets = random_packets_of_count(5);
    let path = resolve_mock_path(
        PEERS_CHAIN[0].public().to_address(),
        PEERS_CHAIN[1..3].iter().map(|k| k.public().to_address()).collect(),
    )
    .await?;

    let out_msgs = make_outgoing_packets(&packets, path);
    apis[0].0.send_all(&mut futures::stream::iter(out_msgs).map(Ok)).await?;

    let mut received = apis[2]
        .1
        .by_ref()
        .take(packets.len())
        .map(|(_, data)| data.data)
        .collect::<Vec<_>>()
        .timeout(futures_time::time::Duration::from(TIMEOUT))
        .await
        .context("healthy packets must arrive after adversarial garbage")?;
    received.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    packets.sort_by(|a, b| a.plain_text.cmp(&b.plain_text));
    assert_eq!(received, packets);

    let mut winning = 0usize;
    while winning < packets.len() {
        let evt = ticket_channels[1]
            .next()
            .timeout(futures_time::time::Duration::from(TIMEOUT))
            .await
            .context("relay must still win tickets for valid packets")?
            .context("relay ticket channel closed")?;
        if matches!(evt, TicketEvent::WinningTicket(_)) {
            winning += 1;
        }
    }
    assert_eq!(winning, packets.len());

    processes.abort_all();
    Ok(())
}

/// Tiny ack buffer capacities on a single-threaded cooperative Edge profile must not deadlock.
#[serial]
#[test_log::test(tokio::test)]
async fn tile_engine_handles_tiny_ack_buffers_on_single_cooperative_thread() -> anyhow::Result<()> {
    let packet_count = 10;
    let packets = random_packets_of_count(packet_count);

    let cfg = PacketPipelineConfig {
        ack_config: AcknowledgementPipelineConfig {
            ack_out_buffer_size: 2,
            ticket_ack_buffer_size: 2,
            ..Default::default()
        },
        engine: PipelineEngine::Tile(TilePipelineConfig {
            decode_tiles: None,
            encode_tiles: None,
            memory_profile: TileMemoryProfile::Edge,
            pin_cores: false,
            ..Default::default()
        }),
        ..Default::default()
    };

    let (wire_apis, mut apis, _ticket_channels, processes) = peer_setup_for_with_cfg(3, cfg).await?;

    let path = resolve_mock_path(
        PEERS_CHAIN[0].public().to_address(),
        PEERS_CHAIN[1..3].iter().map(|k| k.public().to_address()).collect(),
    )
    .await?;

    tokio::task::spawn(emulate_channel_communication(wire_apis));

    let out_msgs = make_outgoing_packets(&packets, path);
    apis[0].0.send_all(&mut futures::stream::iter(out_msgs).map(Ok)).await?;

    let received = apis[2]
        .1
        .by_ref()
        .take(packet_count)
        .map(|(_, data)| data.data)
        .collect::<Vec<_>>()
        .timeout(futures_time::time::Duration::from(TIMEOUT))
        .await
        .context("single-thread cooperative tile pipeline deadlocked on small ack buffers")?;

    assert_eq!(received.len(), packet_count);
    processes.abort_all();
    Ok(())
}
