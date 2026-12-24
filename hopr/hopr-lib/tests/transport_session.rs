use hopr_lib::testing::fixtures::{
    MINIMUM_INCOMING_WIN_PROB, TEST_GLOBAL_TIMEOUT, TestNodeConfig, chain_propagation_delay, cluster_fixture,
};
#[cfg(feature = "session-client")]
use {
    futures::future::try_join_all, hopr_chain_connector::blokli_client::BlokliQueryClient,
    hopr_lib::api::types::primitive::prelude::HoprBalance, hopr_lib::testing::hopr::ChannelGuard,
    rand::seq::SliceRandom, rstest::*, serial_test::serial,
};

const FUNDING_AMOUNT: &str = "500 wxHOPR";

#[rstest]
#[case(0)]
#[case(1)]
#[case(2)]
#[case(3)]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
/// Tests n-hop session establishment over a fully connected channel network.
///
/// Creates a cluster sized exactly to `hops + 2` nodes (0-hop: 2, 1-hop: 3, etc.)
/// and opens bidirectional channels between every pair, so the path planner has
/// the full graph available.
///
/// - 0-hop: 2 nodes, no channels needed (direct connection)
/// - n-hop (n >= 1): n+2 nodes with n*(n+1) bidirectional channels
async fn create_n_hop_session(#[case] hops: usize) -> anyhow::Result<()> {
    // 2-hop and 3-hop tests are too slow under coverage instrumentation
    #[allow(unexpected_cfgs)]
    if cfg!(coverage) && hops > 1 {
        return Ok(());
    }

    let node_count = if hops == 0 { 2 } else { hops + 2 };
    let cluster = cluster_fixture(vec![
        TestNodeConfig::with_probability(MINIMUM_INCOMING_WIN_PROB);
        node_count
    ]);
    let mut nodes: Vec<&_> = cluster.iter().collect();
    nodes.shuffle(&mut rand::rng());

    let src = nodes[0];
    let dst = nodes[nodes.len() - 1];
    let mid = &nodes[1..nodes.len() - 1];

    tracing::info!(hops, src = %src.address(), dst = %dst.address(), "session test node mapping");

    // For n-hop (n >= 1), open channels between ALL pairs to create a fully connected network,
    // so the path planner can leverage the full graph data.
    let all_channels = if hops > 0 {
        let funding = FUNDING_AMOUNT.parse::<HoprBalance>()?;
        let mut channels = Vec::new();
        for i in 0..nodes.len() {
            for j in 0..nodes.len() {
                if i != j {
                    channels.push(
                        ChannelGuard::open_channel_between_nodes(
                            nodes[i].instance.clone(),
                            nodes[j].instance.clone(),
                            funding,
                        )
                        .await?,
                    );
                }
            }
        }
        channels
    } else {
        Vec::new()
    };

    // Wait for channel state to propagate across all nodes by polling the graph
    // instead of using a fixed sleep. Each node must see all N*(N-1) open channels.
    if !all_channels.is_empty() {
        let chain_info = cluster.chain_client.query_chain_info().await?;
        let timeout = chain_propagation_delay(&chain_info) * 12;
        cluster.wait_for_channel_graph(src, all_channels.len(), timeout).await?;
    }

    let path: Vec<&_> = std::iter::once(src)
        .chain(mid.iter().copied())
        .chain(std::iter::once(dst))
        .collect();

    // Disable the SURB balancer so its background replenishment traffic does not
    // exhaust the 100 wxHOPR channels (10 tickets at win_prob=0.2) before the
    // handshake completes. This test verifies session establishment, not SURB management.
    let _session = cluster.create_session_with(&path, Default::default(), None).await?;

    // TODO: check here that the destination sees the new session created

    try_join_all(
        all_channels
            .into_iter()
            .map(move |guard| async move { guard.try_close_channels_all_channels().await }),
    )
    .await?;

    Ok(())
}

// =========================================================================
//  Bidirectional data flow through sessions
// =========================================================================

use std::{str::FromStr, time::Duration};

use anyhow::Context;
use futures::{AsyncReadExt, AsyncWriteExt};
use hopr_lib::{
    api::node::HoprSessionClientOperations,
    exports::{
        network::types::prelude::{IpOrHost, SealedHost},
        transport::{SessionCapability, session::counters::routing_resolution_surb_timeout_count},
    },
};

/// Run bidirectional echo on a session, verifying data round-trips via EchoServer.
async fn verify_session_echo(
    entry_session: &mut hopr_lib::exports::transport::HoprSession,
    label: &str,
) -> anyhow::Result<()> {
    let msg: [u8; 32] = hopr_lib::api::types::crypto_random::random_bytes();

    let mut echoed = vec![0u8; 32];
    tokio::time::timeout(Duration::from_secs(10), async {
        entry_session.write_all(&msg).await?;
        entry_session.flush().await?;
        entry_session.read_exact(&mut echoed).await?;
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("{label}: echo round-trip timeout"))??;
    assert_eq!(&msg[..], &echoed[..], "{label}: echo mismatch");

    tracing::info!("{label}: echo verified");
    Ok(())
}

#[rstest]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
/// 0-hop bidirectional data flow through a HOPR session.
async fn capture_direct_session() -> anyhow::Result<()> {
    let cluster = cluster_fixture(vec![TestNodeConfig::default(); 2]);
    assert_eq!(cluster.size(), 2);

    let src = &cluster[0];
    let dst = &cluster[1];

    let ip = IpOrHost::from_str(":0")?;
    let (mut session, _) = src
        .inner()
        .connect_to(
            dst.address(),
            hopr_lib::exports::transport::SessionTarget::UdpStream(SealedHost::Plain(ip)),
            hopr_lib::HoprSessionClientConfig {
                forward_path: 0.try_into()?,
                return_path: 0.try_into()?,
                capabilities: SessionCapability::Segmentation | SessionCapability::NoRateControl,
                pseudonym: None,
                pix_pool: Default::default(),
                surb_management: None,
                max_surbs_per_data_packet: usize::MAX,
                flow_control: None,
                max_frame_age: None,
                max_frames_behind_gap: None,
            },
        )
        .await?;
    verify_session_echo(&mut session, "0-hop").await?;
    Ok(())
}

#[rstest]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
/// 1-hop bidirectional data flow through a HOPR session via a relay.
///
/// SURB balancing is not used — with `max_surbs_per_data_packet: usize::MAX`, each small
/// data packet (32 bytes) carries enough SURBs alongside the payload for a
/// symmetric 1:1 echo pattern (1 SURB delivered → 1 reply).
async fn capture_one_hop_session() -> anyhow::Result<()> {
    let cluster = cluster_fixture(vec![
        TestNodeConfig::default(),                                   // src:  win_prob=1.0
        TestNodeConfig::with_probability(MINIMUM_INCOMING_WIN_PROB), // relay: win_prob=0.2
        TestNodeConfig::default(),                                   // dst:  win_prob=1.0
    ]);
    let src = &cluster[0];
    let relay = &cluster[1];
    let dst = &cluster[2];

    // Open path channels in both directions for forward and SURB return routing
    let funding = FUNDING_AMOUNT.parse::<HoprBalance>()?;
    let mut channels = Vec::new();
    for (from, to) in [(src, relay), (relay, dst), (dst, relay), (relay, src)] {
        channels
            .push(ChannelGuard::open_channel_between_nodes(from.instance.clone(), to.instance.clone(), funding).await?);
    }

    let chain_info = cluster.chain_client.query_chain_info().await?;
    cluster
        .wait_for_channel_graph(src, channels.len(), chain_propagation_delay(&chain_info) * 6)
        .await?;

    let ip = IpOrHost::from_str(":0")?;
    let (mut session, _) = src
        .inner()
        .connect_to(
            dst.address(),
            hopr_lib::exports::transport::SessionTarget::UdpStream(SealedHost::Plain(ip)),
            hopr_lib::HoprSessionClientConfig {
                forward_path: 1.try_into()?,
                return_path: 1.try_into()?,
                capabilities: SessionCapability::Segmentation | SessionCapability::NoRateControl,
                pseudonym: None,
                pix_pool: Default::default(),
                surb_management: None,
                max_surbs_per_data_packet: usize::MAX,
                flow_control: None,
                max_frame_age: None,
                max_frames_behind_gap: None,
            },
        )
        .await?;
    verify_session_echo(&mut session, "1-hop").await?;

    try_join_all(
        channels
            .into_iter()
            .map(|guard| async move { guard.try_close_channels_all_channels().await }),
    )
    .await?;

    Ok(())
}

// =========================================================================
//  The Exit's SURB-level reports, for every kind of Session
// =========================================================================
//
// The Exit runs a SURB-level keep-alive stream on every Session, one packet every
// `surb_balance_notify_period` (15 s by default). Every such packet is return-routed, so it spends one
// SURB from the Exit's store for the Session. When the Entry runs no SURB balancer, nothing replenishes
// that buffer beyond what the Entry's own outgoing packets carry; it drains, and once it is empty each
// further keep-alive waits out `surb_resolution_wait` and is dropped with "no SURB for its return path
// within the wait". A report already queued when a client request arrives takes the SURB that request
// needed, which is the client-visible stall gnosis_vpn#748 reports.
//
// So the Exit sends a report only to an Entry that has shown it refills, by any keep-alive from its
// balancer (a manual ping does not count), and only while it holds a SURB to send it on. That is
// decided from what the Exit observes and not from what the Entry announced, and it holds for both
// kinds of Session:
//
// * rate-controlled (the Exit runs a balancer of its own), with an Entry that balances or one that does not;
// * `NoRateControl` (the Exit runs none), likewise.
//
// These tests pin the cluster-visible half of that: that no shape of Session drops packets, and that a
// Session that is left alone still carries traffic afterwards. That the reports are delivered to a
// balancing Entry, and what they say, cannot be seen from here (a zero drop count holds whether or not
// any report arrived). It is pinned by `exit_level_reports_follow_the_entry` in `hopr-transport-session`.
//
// The period is compressed so that a drain would complete inside a test against the unfixed code.

/// The Exit's SURB-level notification period. The shipped default is 15 s; compressed here so that
/// an unfixed Exit would drain the buffer inside a test. The floor the manager enforces is 1 s.
const NOTIFY_PERIOD: Duration = Duration::from_secs(1);

/// How long a Session is driven after establishment — many times the period, so a drain that still
/// happened would be unmistakable.
const OBSERVE: Duration = Duration::from_secs(25);

/// Pacing of the Entry's own traffic, which is what refreshes the Exit's idle timer.
///
/// Deliberately four times the notification period: each ping also hands the Exit one SURB, so pinging
/// faster than the notification spends them would hide a drain behind the traffic.
const PING: Duration = Duration::from_secs(4);

/// The Exit's routing wait for a missing return SURB.
///
/// hoprd configures 1 s for its 3 s frame timeout. With the library default of 6 s each drop would
/// spend six periods waiting for a SURB that is not coming, and far fewer would complete inside the
/// observation window.
const SURB_WAIT: Duration = Duration::from_secs(1);

/// A two-node cluster with a long idle timeout on both nodes and a short routing wait.
///
/// `notify_period` is the Exit's `surb_balance_notify_period`; the fixture otherwise pins it to
/// `None`, which would disable the very stream under test.
///
/// Both nodes raise their idle timeout, and the Entry's matters as much as the Exit's: a Session is
/// evicted once *either* side sees no traffic for its own timeout, and this fixture's default is
/// 2.5 s — shorter than one [`PING`] interval, so the Entry would evict a Session whose own traffic
/// had not yet arrived. That produced a silent stall rather than a test failure until the pings were
/// made to assert, which is why the fixture states the constraint here rather than relying on the
/// default.
fn surb_report_cluster(notify_period: Option<Duration>) -> hopr_lib::testing::fixtures::ClusterGuard {
    let idle_timeout_ms = Duration::from_secs(60).as_millis() as u64;
    cluster_fixture(vec![
        TestNodeConfig {
            win_prob: 1.0,
            idle_timeout_ms,
            ..Default::default()
        },
        TestNodeConfig {
            win_prob: 1.0,
            idle_timeout_ms,
            pipeline: Some(hopr_lib::exports::transport::protocol::PacketPipelineConfig {
                surb_resolution_wait: Some(SURB_WAIT),
                ..Default::default()
            }),
            surb_balance_notify_period: notify_period,
            ..Default::default()
        },
    ])
}

/// The Session shapes under test, with SURB balancing under the caller's control.
///
/// `capabilities` decides whether the Exit runs a balancer: `NoRateControl` is the shape gnosis_vpn
/// opens for its bridge and probe sessions, and its absence is the rate-controlled default. Whether
/// the Entry balances is `surb_target`: `Some` runs a balancer on the Entry, `None` none.
fn surb_report_session_config(
    capabilities: hopr_lib::SessionCapabilities,
    surb_target: Option<u64>,
) -> anyhow::Result<hopr_lib::HoprSessionClientConfig> {
    Ok(hopr_lib::HoprSessionClientConfig {
        forward_path: hopr_lib::HopRouting::try_from(0usize)?,
        return_path: hopr_lib::HopRouting::try_from(0usize)?,
        capabilities,
        pseudonym: None,
        pix_pool: Default::default(),
        surb_management: surb_target.map(|target_surb_buffer_size| hopr_lib::SurbBalancerConfig {
            target_surb_buffer_size,
            ..Default::default()
        }),
        // One SURB per packet, which is what the client's balancer asks for on this branch.
        max_surbs_per_data_packet: 1,
        flow_control: None,
        max_frame_age: None,
        max_frames_behind_gap: None,
    })
}

/// Drives the Session with a ping every [`PING`] for `total`, returning the SURB-timeout drops the
/// node made on the way.
///
/// The pings keep the Session from being evicted and each hands the Exit one SURB for its reply, so a
/// Session that still starves is spending SURBs faster than one ping at a time can supply them.
///
/// A ping that fails is not ignored. The drops are measured as a delta of a process-global counter,
/// so a Session that died halfway through would otherwise read as "zero drops" — the same result the
/// fix is meant to produce, indistinguishable from it. So every ping must succeed, the last one
/// included: nothing closes the Session as the window ends, and each ping waits for its reply under
/// its own timeout, so a failure anywhere is a reply the Exit could not send.
///
/// The counter is process-global and every node in the cluster shares it, so the delta covers all of
/// them. That is sound here because the Exit is the only node that originates *return-routed* packets
/// in these tests — the Entry's own traffic is forward-routed — and each test builds its own cluster.
async fn drive_session(session: &mut hopr_lib::HoprSession, total: Duration) -> anyhow::Result<usize> {
    let started = tokio::time::Instant::now();
    let before = routing_resolution_surb_timeout_count();
    let mut buf = [0u8; 4];
    // The one-based numbers of the pings that failed.
    let mut failed_pings = Vec::new();
    let mut pings = 0usize;
    while started.elapsed() < total {
        let ping = tokio::time::timeout(PING * 3, async {
            session.write_all(b"ping").await?;
            session.flush().await?;
            session.read_exact(&mut buf).await
        })
        .await;
        pings += 1;
        if !matches!(ping, Ok(Ok(()))) {
            failed_pings.push(pings);
        }
        tokio::time::sleep(PING).await;
    }

    if let Some(failed) = failed_pings.first() {
        anyhow::bail!(
            "ping {failed} of {pings} failed (failed pings: {failed_pings:?}), so the Session did not carry all of \
             its reply traffic and its drop count does not measure the fix"
        );
    }
    Ok(routing_resolution_surb_timeout_count() - before)
}

/// The Session an Entry without a balancer opens: no `surb_management`, so it attaches one SURB to each
/// data packet and sends no keep-alive.
async fn open_session_without_a_balancer(
    cluster: &hopr_lib::testing::fixtures::ClusterGuard,
    capabilities: hopr_lib::SessionCapabilities,
) -> anyhow::Result<hopr_lib::HoprSession> {
    let ip = IpOrHost::from_str(":0")?;
    let (session, _cfg) = cluster[0]
        .inner()
        .connect_to(
            cluster[1].address(),
            hopr_lib::exports::transport::SessionTarget::UdpStream(SealedHost::Plain(ip)),
            surb_report_session_config(capabilities, None)?,
        )
        .await
        .context("the session must establish")?;
    Ok(session)
}

/// The bug: a Session whose Entry runs no balancer must not drop packets for want of a SURB, whether
/// or not the Exit runs one itself.
///
/// The Entry sends no keep-alive, so the Exit has no sign that anything reads its reports and sends
/// none. `no_rate_control` is the shape gnosis_vpn#748 reports; `rate_controlled` is the same Entry on
/// the default Session, which used to be sent the reports whatever it ran.
///
/// Before the fix this dropped a packet every period. On the `no_rate_control` shape that was measured
/// at 19–20 drops in this window, at exactly the period's cadence, with the Exit's own
/// `announced_surb_target=… effective=…` derivation confirming it was the notification stream doing it.
/// On the `rate_controlled` shape, against the code that only gated on the announced target, the log
/// showed a drop about every second for the whole window; the exact count was not recorded.
#[rstest]
#[case::rate_controlled(SessionCapability::Segmentation.into())]
#[case::no_rate_control(SessionCapability::Segmentation | SessionCapability::NoRateControl)]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
async fn an_entry_without_a_balancer_triggers_no_surb_drops(
    #[case] capabilities: hopr_lib::SessionCapabilities,
) -> anyhow::Result<()> {
    let cluster = surb_report_cluster(Some(NOTIFY_PERIOD));
    let mut session = open_session_without_a_balancer(&cluster, capabilities).await?;

    let drops = drive_session(&mut session, OBSERVE).await?;
    tracing::info!(drops, "SURB timeout drops observed");
    assert_eq!(
        0, drops,
        "an Exit Session whose Entry runs no balancer has a level report to deliver to no one, so every one of them \
         is a SURB spent for nothing; {drops} were dropped where none should have been originated"
    );
    Ok(())
}

/// An idle Session is the starkest case: no traffic at all, so any drop is attributable to the Exit
/// alone rather than competing with the client's own requests for the last SURB.
///
/// A zero drop count is also what a Session that has died reads as, so it is followed by a ping that
/// must come back: the Session was quiet because it was gated, not because it was gone.
#[rstest]
#[case::rate_controlled(SessionCapability::Segmentation.into())]
#[case::no_rate_control(SessionCapability::Segmentation | SessionCapability::NoRateControl)]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
async fn an_idle_session_without_a_balancer_originates_nothing_it_cannot_pay_for(
    #[case] capabilities: hopr_lib::SessionCapabilities,
) -> anyhow::Result<()> {
    let cluster = surb_report_cluster(Some(NOTIFY_PERIOD));
    let mut session = open_session_without_a_balancer(&cluster, capabilities).await?;

    let before = routing_resolution_surb_timeout_count();
    tokio::time::sleep(OBSERVE).await;
    let drops = routing_resolution_surb_timeout_count() - before;

    tracing::info!(drops, "drops from an idle session");
    assert_eq!(0, drops, "an idle Session must not originate reports it cannot pay for");

    let mut buf = [0u8; 4];
    tokio::time::timeout(PING * 3, async {
        session.write_all(b"ping").await?;
        session.flush().await?;
        session.read_exact(&mut buf).await
    })
    .await
    .context("the ping after the idle window timed out, so the Session was gone and the drop count meant nothing")?
    .context("the ping after the idle window failed, so the Session was gone and the drop count meant nothing")?;
    Ok(())
}

/// An Entry that *does* balance must not starve either, and the Exit's reports to it are paid for.
///
/// Its keep-alives show the Exit that it refills, so the reports are sent; the Entry's balancer answers
/// each with a SURB, which is why nothing is dropped. `rate_controlled` is the Session with a balancer
/// on each side, `no_rate_control` the one with a balancer on the Entry only. That the reports are
/// actually delivered is asserted at unit level instead (`exit_level_reports_follow_the_entry` in
/// `hopr-transport-session`) — a cluster test cannot see them, since a zero drop count holds whether or
/// not any report arrived.
#[rstest]
#[case::rate_controlled(SessionCapability::Segmentation.into())]
#[case::no_rate_control(SessionCapability::Segmentation | SessionCapability::NoRateControl)]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
async fn a_balanced_entry_is_not_starved_by_the_exits_reports(
    #[case] capabilities: hopr_lib::SessionCapabilities,
) -> anyhow::Result<()> {
    let cluster = surb_report_cluster(Some(NOTIFY_PERIOD));
    let ip = IpOrHost::from_str(":0")?;
    let (mut session, _cfg) = cluster[0]
        .inner()
        .connect_to(
            cluster[1].address(),
            hopr_lib::exports::transport::SessionTarget::UdpStream(SealedHost::Plain(ip)),
            // A small target: the production default of 7000 is indistinguishable from "never starves"
            // against this cluster's buffers.
            surb_report_session_config(capabilities, Some(64))?,
        )
        .await
        .context("the session must establish")?;

    let drops = drive_session(&mut session, OBSERVE).await?;
    tracing::info!(drops, "drops with Entry-side SURB management");
    assert_eq!(
        0, drops,
        "an Entry-side balancer is what the Exit's notification exists to inform, and it must keep the Exit supplied"
    );
    Ok(())
}

/// Default multi-SURB piggybacking (`max_surbs_per_data_packet == 8`) must converge to the
/// balancer's target on the Exit and stop growing, rather than filling and overflowing the Exit's
/// SURB ring across sustained small-packet traffic — both below `distress_threshold` (500) where
/// `SurbDistress` stays asserted and above it where distress clears.
#[rstest]
#[case::below_distress_threshold(200, 60)]
#[case::above_distress_threshold(600, 80)]
#[serial]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[cfg(feature = "session-client")]
async fn default_multi_surb_piggybacking_keeps_exit_surb_balance_bounded(
    #[case] target: u64,
    #[case] wave_packets: usize,
) -> anyhow::Result<()> {
    use hopr_lib::{api::node::HasTransportApi as _, exports::transport::SurbStore as _};

    let cluster = surb_report_cluster(Some(NOTIFY_PERIOD));
    let ip = IpOrHost::from_str(":0")?;
    let default_max_surbs = hopr_lib::HoprSessionClientConfig::default().max_surbs_per_data_packet;
    assert!(
        default_max_surbs > 1,
        "this test exercises multi-SURB piggybacking under the default config (got {default_max_surbs})"
    );

    let drops_before = routing_resolution_surb_timeout_count();
    let (mut session, _cfg) = cluster[0]
        .inner()
        .connect_to(
            cluster[1].address(),
            hopr_lib::exports::transport::SessionTarget::UdpStream(SealedHost::Plain(ip)),
            hopr_lib::HoprSessionClientConfig {
                forward_path: hopr_lib::HopRouting::try_from(0usize)?,
                return_path: hopr_lib::HopRouting::try_from(0usize)?,
                capabilities: SessionCapability::Segmentation.into(),
                surb_management: Some(hopr_lib::SurbBalancerConfig {
                    target_surb_buffer_size: target,
                    max_surbs_per_sec: 100,
                    ..Default::default()
                }),
                max_surbs_per_data_packet: default_max_surbs,
                ..Default::default()
            },
        )
        .await
        .context("the session must establish")?;

    let exit_store = cluster[1].inner().transport().surb_store();
    let ring_ceiling = exit_store
        .admitted_ring_ceiling(session.id())
        .context("the Exit must admit a SURB ring for the established session")?;
    let target_usize = usize::try_from(target)?;
    assert!(
        ring_ceiling > target_usize,
        "fixture: ring ceiling ({ring_ceiling}) must exceed target ({target}) so overshoot is observable before \
         eviction"
    );

    // Each 32-byte echo has room for 8 SURBs while consuming 1 (+7 net SURBs/packet if ungated).
    // Two waves offer far more SURB slots than `ring_ceiling`, so ungated piggybacking would slam
    // into and overflow the ring, whereas gated piggybacking settles near `target`.
    const SURB_SETTLING_SLACK: usize = 64;
    let upper_bound = (target_usize + SURB_SETTLING_SLACK).min(ring_ceiling - 1);
    for wave in 1..=2 {
        for i in 0..wave_packets {
            verify_session_echo(&mut session, &format!("wave-{wave}-pkt-{i}")).await?;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;

        let held = exit_store.surbs_held();
        tracing::info!(
            wave,
            held,
            target,
            upper_bound,
            ring_ceiling,
            "Exit SURB stock after wave"
        );
        assert!(held > 0, "wave {wave}: Exit must hold SURBs after echo traffic");
        assert!(
            held <= upper_bound,
            "wave {wave}: Exit SURB stock ({held}) exceeded bound ({upper_bound}, target {target}, ring ceiling \
             {ring_ceiling}); organic multi-SURB piggybacking is overshooting the balancer target"
        );
    }

    let drops = routing_resolution_surb_timeout_count() - drops_before;
    assert_eq!(
        0, drops,
        "bounded organic piggybacking must not starve the Exit's return path"
    );
    Ok(())
}
