//! A 3-node cluster on `[::1]` (real QUIC transport, mock Blokli chain). The tests pass without
//! checking anything, and say so on stderr, when `[::1]` cannot be bound.

use std::str::FromStr;

use anyhow::Context;
use hopr_lib::{
    HopRouting, HoprSessionClientConfig,
    api::node::{HasTransportApi, HoprSessionClientOperations, IncentiveChannelOperations},
    config::HostType,
    exports::{
        network::types::prelude::{IpOrHost, SealedHost},
        transport::{SessionCapabilities, SessionTarget},
    },
    testing::fixtures::{ClusterGuard, TEST_GLOBAL_TIMEOUT, TestNodeConfig, cluster_fixture},
};
use rstest::*;
use serial_test::serial;

const IPV6_LOOPBACK: &str = "::1";

/// The cluster on `[::1]`, or `None` when it cannot be bound.
#[fixture]
#[once]
fn ipv6_cluster() -> Option<ClusterGuard> {
    if let Err(error) = std::net::UdpSocket::bind((IPV6_LOOPBACK, 0)) {
        eprintln!("[::1] cannot be bound ({error}), skipping the IPv6 cluster tests");
        return None;
    }

    let node = TestNodeConfig {
        host: HostType::IPv6(IPV6_LOOPBACK.into()),
        ..TestNodeConfig::default()
    };
    Some(cluster_fixture(vec![node; 3]))
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Every node announces its configured `/ip6/` address.
async fn nodes_should_announce_their_ipv6_address(ipv6_cluster: &Option<ClusterGuard>) -> anyhow::Result<()> {
    let Some(cluster) = ipv6_cluster else {
        return Ok(());
    };
    let [node] = cluster.sample_nodes::<1>();

    let peers = node
        .inner()
        .announced_peers()
        .await
        .context("should get announced peers")?;

    assert_eq!(peers.len(), cluster.size());
    for peer in peers {
        let multiaddrs = peer.get_multiaddrs();
        assert!(!multiaddrs.is_empty(), "{} announced no multiaddress", peer.chain_addr);
        for multiaddr in multiaddrs {
            assert!(
                multiaddr.to_string().starts_with("/ip6/::1/"),
                "{} announced {multiaddr}, expected an /ip6/::1/ address",
                peer.chain_addr
            );
        }
    }

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Every node reaches every other node over IPv6.
async fn ping_should_succeed_between_all_nodes_over_ipv6(ipv6_cluster: &Option<ClusterGuard>) -> anyhow::Result<()> {
    let Some(cluster) = ipv6_cluster else {
        return Ok(());
    };

    for src in cluster.iter() {
        for dst in cluster.iter().filter(|dst| dst.peer_id() != src.peer_id()) {
            let dst_key = hopr_lib::peer_id_to_offchain_key(&dst.peer_id())?;
            src.inner()
                .transport()
                .ping(&dst_key)
                .await
                .with_context(|| format!("{} failed to ping {}", src.peer_id(), dst.peer_id()))?;
        }
    }

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// A session between two nodes carries its keep-alive over IPv6.
async fn session_should_be_kept_alive_over_ipv6(ipv6_cluster: &Option<ClusterGuard>) -> anyhow::Result<()> {
    let Some(cluster) = ipv6_cluster else {
        return Ok(());
    };
    let [src, dst] = cluster.sample_nodes::<2>();

    let (_session, configurator) = src
        .inner()
        .connect_to(
            dst.address(),
            SessionTarget::UdpStream(SealedHost::Plain(IpOrHost::from_str(":0")?)),
            HoprSessionClientConfig {
                forward_path: HopRouting::try_from(0_usize)?,
                return_path: HopRouting::try_from(0_usize)?,
                capabilities: SessionCapabilities::empty(),
                pseudonym: None,
                pix_pool: Default::default(),
                surb_management: None,
                max_surbs_per_data_packet: 1,
                flow_control: None,
                max_frame_age: None,
                max_frames_behind_gap: None,
            },
        )
        .await
        .context("failed to open a session over IPv6")?;

    configurator
        .ping()
        .await
        .context("failed to keep the session alive over IPv6")?;

    Ok(())
}
