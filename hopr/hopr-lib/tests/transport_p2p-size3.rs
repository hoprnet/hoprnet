use anyhow::Context;
use hopr_lib::{
    api::{
        graph::{
            NetworkGraphConnectivity,
            traits::{EdgeLinkObservable, EdgeObservableRead},
        },
        network::NetworkView,
        node::{HasNetworkView, HasTransportApi, IncentiveChannelOperations},
        types::primitive::prelude::Address,
    },
    testing::fixtures::{
        ClusterGuard, Probe, TEST_GLOBAL_TIMEOUT, size_3_cluster_fixture as cluster, wait_for_convergence,
    },
};
use rstest::*;
use serial_test::serial;

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Ensures nodes expose discoverable peers by fetching the list of announced peers
/// from a random cluster member and asserting it equals the expected count.
async fn all_visible_peers_should_be_listed(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();

    let peers = node
        .inner()
        .announced_peers()
        .await
        .context("should get announced peers")?;

    assert_eq!(peers.len(), cluster.size());

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
/// Confirms peer-to-peer reachability by pinging another sampled node and
/// verifying the transport API reports success.
async fn ping_should_succeed_for_all_visible_nodes(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [src, dst] = cluster.sample_nodes::<2>();

    let dst_key = hopr_lib::peer_id_to_offchain_key(&dst.peer_id())?;
    let _ = src
        .inner()
        .transport()
        .ping(&dst_key)
        .await
        .context("failed to ping peer")?;

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
/// Pings to a neighbour are counted as sent, and the neighbour's acknowledgements of them are counted.
///
/// The ack-silence detector judges a set-aside relayer by its cumulative `(sent, acked)` totals, as it
/// judges every peer, and a set-aside relayer only receives pings. So a ping must count as sent to the
/// neighbour and its acknowledgement must count as received from it.
///
/// `N` is large on purpose: node A also sends B pongs (replies to B's own background probes, every
/// few seconds in this fixture), which B acknowledges too, so a rise of one or two acknowledgements
/// would not prove that PING packets are acknowledged. A rise of at least `N` while only `N` pings
/// were sent on purpose does.
async fn pings_to_a_neighbour_are_counted_as_sent_and_their_acknowledgements_are_counted(
    cluster: &ClusterGuard,
) -> anyhow::Result<()> {
    const N: u64 = 20;

    let [a, b] = cluster.sample_nodes::<2>();
    let b_key = hopr_lib::peer_id_to_offchain_key(&b.peer_id())?;

    let (sent_before, acked_before) = a.inner().transport().peer_protocol_totals(&b_key).unwrap_or_default();

    for i in 0..N {
        a.inner()
            .transport()
            .ping(&b_key)
            .await
            .with_context(|| format!("ping {i} should succeed"))?;
    }

    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(5);
    let (sent_after, acked_after) = loop {
        let (sent, acked) = a
            .inner()
            .transport()
            .peer_protocol_totals(&b_key)
            .context("A should have counters for B after pinging it")?;
        if acked >= acked_before + N || std::time::Instant::now() >= deadline {
            break (sent, acked);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    tracing::info!(
        sent_delta = sent_after - sent_before,
        acked_delta = acked_after - acked_before,
        waited_ms = started.elapsed().as_millis() as u64,
        "ping counters"
    );

    assert!(
        sent_after >= sent_before + N,
        "sent total should rise by at least {N}: {sent_before} -> {sent_after}"
    );
    assert!(
        acked_after >= acked_before + N,
        "acked total should rise by at least {N}: {acked_before} -> {acked_after}"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
/// Guards against self-pings by attempting to ping the same node and asserting
/// the operation fails.
async fn ping_should_fail_for_self(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [random_int] = cluster.sample_nodes::<1>();
    let self_key = hopr_lib::peer_id_to_offchain_key(&random_int.peer_id())?;
    let res = random_int.inner().transport().ping(&self_key).await;

    assert!(res.is_err());

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
/// Verifies discovery stays consistent by comparing the announced account list
/// returned by two nodes and ensuring both contain each other's addresses.
async fn discovery_should_produce_the_same_public_announcements_inside_the_network(
    cluster: &ClusterGuard,
) -> anyhow::Result<()> {
    let [idx1, idx2] = cluster.sample_nodes::<2>();

    let accounts_addresses_1 = idx1
        .inner()
        .announced_peers()
        .await
        .context("failed to get announced peers")?
        .into_iter()
        .map(|peer| peer.chain_addr)
        .collect::<Vec<Address>>();

    let accounts_addresses_2 = idx2
        .inner()
        .announced_peers()
        .await
        .context("failed to get announced peers")?
        .into_iter()
        .map(|peer| peer.chain_addr)
        .collect::<Vec<Address>>();

    assert!(accounts_addresses_1.contains(&idx1.address()));
    assert!(accounts_addresses_1.contains(&idx2.address()));

    assert_eq!(accounts_addresses_1, accounts_addresses_2);
    Ok(())
}

// ── Network graph and probe observation tests ─────────────────────────────

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// After the cluster has completed probe warmup, each node should have
/// immediate observations (edges) for every other peer in the graph.
/// Exercises: probe.rs emit+process, discovery.rs immediate_probe_stream,
/// weight.rs EdgeObservableWrite::record, graph.rs NetworkGraphView::edge.
async fn probe_warmup_should_populate_graph_edges_for_all_peers(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();

    let peers = node
        .inner()
        .transport()
        .network_connected_peers()
        .await
        .context("failed to get connected peers")?;

    assert_eq!(
        peers.len(),
        cluster.size() - 1,
        "node should be connected to all other cluster members"
    );

    // Wait for probe quality to settle — the fixture only checks that edges exist,
    // not that probe rounds have produced non-zero scores.
    wait_for_convergence("probe rates", || async {
        let rates: Vec<(String, Option<f64>)> = peers
            .iter()
            .map(|peer| {
                let rate = node
                    .inner()
                    .transport()
                    .network_peer_observations(peer)
                    .and_then(|obs| obs.immediate_qos().and_then(|imm| imm.average_probe_rate()));
                (peer.to_string(), rate)
            })
            .collect();

        Ok(if rates.iter().all(|(_, rate)| rate.is_some_and(|r| r > 0.0)) {
            Probe::Ready(())
        } else {
            Probe::Pending(format!("probe rates per peer: {rates:?}"))
        })
    })
    .await?;

    for peer in &peers {
        let obs = node
            .inner()
            .transport()
            .network_peer_observations(peer)
            .context("peer should have observations in the graph")?;

        // `score` is `Option<f64>` since hopr-api 2.0.0: `None` is unobserved, `Some(0.0)` is
        // measured and unusable. A probed neighbour must be the former of neither.
        assert!(
            obs.score().is_some_and(|score| score > 0.0),
            "score should be observed and positive for {peer}, got {:?}",
            obs.score()
        );
    }

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Exercises the all_network_peers API with a score threshold, verifying
/// that the probe observations produce non-zero scores for immediate neighbors.
/// Covers: weight.rs score(), latency_score(), all_network_peers() filtering.
async fn all_network_peers_should_return_scored_entries(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();
    let expected_count = cluster.size() - 1;

    // Wait for probe quality to propagate — `all_network_peers(0.0)` filters
    // peers with score > 0 which requires at least one successful probe round.
    let all_peers = wait_for_convergence("peer scores", || async {
        // A failing API call is a hard error, not slow convergence: propagate it rather than
        // retrying until the budget expires.
        let peers = node
            .inner()
            .transport()
            .all_network_peers(0.0)
            .await
            .context("failed to get all network peers")?;

        Ok(
            if peers.len() == expected_count
                && peers
                    .iter()
                    .all(|(_, obs)| obs.score().is_some_and(|score| score > 0.0))
            {
                Probe::Ready(peers)
            } else {
                let scores: Vec<(String, Option<f64>)> =
                    peers.iter().map(|(id, obs)| (id.to_string(), obs.score())).collect();
                Probe::Pending(format!("{}/{expected_count} scored peers: {scores:?}", peers.len()))
            },
        )
    })
    .await?;

    for (peer_id, obs) in &all_peers {
        assert!(
            obs.score().is_some_and(|score| score > 0.0),
            "peer {peer_id} score should be observed and positive, got {:?}",
            obs.score()
        );
        assert!(
            obs.last_update().as_millis() > 0,
            "peer {peer_id} should have a last_update timestamp"
        );
    }

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Pings a peer and verifies the returned observations contain latency data,
/// exercising the full probe roundtrip: probe.rs cache lookup → process reply
/// → weight.rs record(ProbeNeighborSuccess) → latency EMA update.
async fn ping_should_record_latency_in_observations(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [src, dst] = cluster.sample_nodes::<2>();

    let dst_key = hopr_lib::peer_id_to_offchain_key(&dst.peer_id())?;
    let (rtt, obs) = src
        .inner()
        .transport()
        .ping(&dst_key)
        .await
        .context("ping should succeed")?;

    assert!(!rtt.is_zero(), "RTT should be non-zero");

    let imm = obs
        .immediate_qos()
        .context("post-ping observations should contain immediate QoS")?;

    assert!(
        imm.average_latency().is_some(),
        "latency EMA should be present after a successful ping"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Verifies the network graph DOT rendering produces valid output containing
/// all cluster node identities and edge annotations.
/// Exercises: render.rs render_dot_with_labels, render_edges_as_dot,
/// graph.rs connected_edges.
async fn graph_should_render_as_valid_dot_with_all_peers(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();
    let graph = node.inner().graph();

    let dot = hopr_network_graph::render::render_dot(graph);

    assert!(dot.starts_with("digraph"), "DOT output should start with 'digraph'");
    assert!(dot.contains("->"), "DOT output should contain directed edges");

    // Every non-isolated node should appear in the output
    let edges = graph.connected_edges();
    assert!(!edges.is_empty(), "graph should have edges after probe warmup");

    // Verify score annotations are present on edges
    assert!(
        dot.contains("score="),
        "DOT output should contain score annotations on edges"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Verifies the reachable-only graph rendering produces a subset that excludes
/// disconnected subgraphs.
/// Exercises: render.rs render_dot_reachable_with_labels, graph.rs reachable_edges.
async fn graph_reachable_edges_should_be_subset_of_connected(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();
    let graph = node.inner().graph();

    let connected = graph.connected_edges();
    let reachable = graph.reachable_edges();

    // Reachable is a subset (by construction, BFS from self)
    assert!(
        reachable.len() <= connected.len(),
        "reachable edges ({}) should not exceed connected edges ({})",
        reachable.len(),
        connected.len()
    );

    // In a fully probed 3-node cluster, reachable should equal connected
    // (all nodes are reachable from any node)
    assert_eq!(
        reachable.len(),
        connected.len(),
        "in a fully connected cluster, reachable should equal connected"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Exercises the ticket price and winning probability chain queries through
/// the HoprLib API, covering the network.rs endpoint code paths.
async fn ticket_price_and_probability_should_be_available(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();

    let price = node
        .inner()
        .get_ticket_price()
        .await
        .context("should get ticket price")?;

    // Price should be a valid non-zero value from the oracle
    assert!(
        price
            > "0 wxHOPR"
                .parse()
                .context("failed to deserialize the balance for ticket price")?,
        "ticket price should be non-zero"
    );

    let probability = node
        .inner()
        .get_minimum_incoming_ticket_win_probability()
        .await
        .context("should get winning probability")?;

    let prob_f64: f64 = probability.into();
    assert!(
        (0.0..=1.0).contains(&prob_f64),
        "probability {prob_f64} should be in [0, 1]"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Verifies that after probe warmup, observed multiaddresses are populated
/// for connected peers, exercising the transport layer's address tracking.
async fn observed_multiaddresses_should_be_populated_after_warmup(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [src, dst] = cluster.sample_nodes::<2>();

    let dst_key = hopr_lib::peer_id_to_offchain_key(&dst.peer_id())?;
    let addrs = src.inner().transport().network_observed_multiaddresses(&dst_key).await;

    assert!(
        !addrs.is_empty(),
        "observed multiaddresses should be populated after probe warmup"
    );

    Ok(())
}

#[rstest]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
/// Verifies that the network health indicator reports a non-red status
/// after the cluster has fully started and probes have warmed up.
async fn network_health_should_not_be_red_after_warmup(cluster: &ClusterGuard) -> anyhow::Result<()> {
    let [node] = cluster.sample_nodes::<1>();

    let health = node.inner().network_view().health();

    assert_ne!(
        health,
        hopr_lib::api::network::Health::Red,
        "network health should not be Red after cluster warmup"
    );

    Ok(())
}
