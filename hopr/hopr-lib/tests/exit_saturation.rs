//! Many clients downloading through one exit (the Gnosis VPN production shape), on a mock chain with
//! the live `piz-palu-prod` ticket price and minimum winning probability.
//!
//! Field report (gnosis-vpn bench, 2026-11-28): once several clients saturate one exit, individual
//! clients (or all of them at once) receive nothing while siblings keep flowing. These tests reproduce
//! that shape on real QUIC with a mock chain: `E` entries -> one shared relay -> one exit, where the
//! exit streams bytes back to every session as fast as it is accepted (the reply direction, which
//! spends SURBs). Sessions use the gnosis_vpn main-session settings (see [`connect_session`]).
//!
//! # Reproducing
//!
//! The cluster is in-process, so saturation comes from CPU shortage. Pin the whole test process to a
//! few cores (Linux; on a 16-core host the same case passes with fair sharing):
//!
//! ```sh
//! taskset -c 0-3 cargo nextest run --release -p hopr-lib --features testing,session-client \
//!     --test exit_saturation -j 1 --run-ignored all --no-capture -E 'test(/case_3/)'
//! ```
//!
//! # Findings (master 1460a08282, 4 cores, 7 clients: red in 6 of 6 runs)
//!
//! - The first sessions to be established flow (~450 KiB/s); later ones degrade in order of establishment and the last
//!   ones receive **0 bytes for the whole 40 s window**. Decode, encode, inbox and unknown-session drop counters stay
//!   at 0 for the whole run.
//! - A starved session's Entry holds a pinned SURB estimate: `level 7187 >= target 6887`, `output 0`, `distress true`,
//!   while the Exit holds `level 5` (it dispatched keep-alives worth 21 of the ~7 200 SURBs minted). The estimate is
//!   `produced - consumed`; `consumed` only advances when a reply arrives, so lost SURBs are indistinguishable from
//!   stored ones and production stops for good (the state
//!   `surb_balancer_pins_estimate_and_collapses_output_under_return_path_loss` models).
//! - The loss is correlated with `cannot find 1 hop path` routing failures (`hopr_transport::path::resolve`, a drop
//!   before encoding) between the starved Entry and the Exit, in either direction, per pair: about 1 000 failures =
//!   starved, 300 to 850 = degraded or recovered late, under 120 = healthy. Seen in four runs. Whether those failures
//!   are the cause or a symptom of the same load is not proven.
//! - Ruled out: kernel UDP receive-buffer drops (2 437 in a red run, 8 881 in a green one); SURBs arriving before the
//!   Exit admitted the session (admission preceded minting); capping only the Exit's pipeline depth to 1 or 2 on 16
//!   cores (fair sharing, no starvation).
//!
//! The test reports per-session KiB per second and the pipeline drop counters; it asserts the
//! symptom, not the mechanism.
#![cfg(feature = "session-client")]

use std::{
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use futures::{AsyncReadExt, StreamExt};
use hopr_chain_connector::blokli_client::BlokliQueryClient;
use hopr_lib::{
    FlowControlConfig, HoprSession, HoprSessionClientConfig, SurbBalancerConfig,
    api::{
        chain::{ChainReadChannelOperations, ChannelSelector},
        node::{HasChainApi, HoprSessionClientOperations, IncentiveChannelOperations},
        types::{internal::prelude::ChannelStatus, primitive::prelude::HoprBalance},
    },
    exports::{
        network::types::prelude::{IpOrHost, SealedHost},
        transport::{PACKET_PAYLOAD_SIZE, SESSION_MTU, SURB_SIZE, SessionCapability, SessionTarget},
    },
    testing::{
        dummies::DownloadServer,
        fixtures::{
            FanInClusterGuard, PIZ_PALU_PROD_WIN_PROB, TEST_GLOBAL_TIMEOUT, TestNodeConfig, build_fan_in_cluster,
            build_piz_palu_prod_blokli_client, chain_propagation_delay,
        },
    },
};
use rstest::rstest;
use serial_test::serial;

// A winning ticket is worth price / win prob = 2.5 wxHOPR on piz-palu-prod, so 100 wxHOPR holds 40.
const CHANNEL_FUNDING: &str = "100 wxHOPR";
const SAMPLE: Duration = Duration::from_secs(1);

/// Per-session received bytes, one entry per [`SAMPLE`] window.
struct DownloadSeries {
    windows: Vec<Vec<u64>>,
}

impl DownloadSeries {
    fn print(&self, label: &str) {
        println!("\n=== {label} (rows = sessions, cols = KiB received per {SAMPLE:?}) ===");
        for (i, row) in self.windows.iter().enumerate() {
            let cells: Vec<String> = row.iter().map(|b| format!("{:>5}", b / 1024)).collect();
            println!("  client{i:<2} {}", cells.join(" "));
        }
    }

    /// Longest run of consecutive zero windows for `session`, from the first window on.
    ///
    /// Sampling starts once every session is established and its SURB buffer filled, and the exit
    /// always has more to send, so a zero window is never legitimate idleness. A session that never
    /// receives anything is therefore a stall of the whole series, not a pass.
    fn longest_stall(&self, session: usize) -> usize {
        let (mut longest, mut run) = (0, 0);
        for &bytes in &self.windows[session] {
            if bytes == 0 {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        longest
    }
}

/// Process-wide pipeline drop counters (every node of the in-process cluster adds to them).
struct PipelineCounters {
    decode_timeout: u64,
    encode_timeout: u64,
    session_inbox: u64,
    session_unknown: u64,
    routing_failures: u64,
}

impl PipelineCounters {
    fn now() -> Self {
        Self {
            decode_timeout: hopr_utils::parallelize::cpu::decode_timeout_drop_count() as u64,
            encode_timeout: hopr_utils::parallelize::cpu::encode_timeout_drop_count() as u64,
            session_inbox: hopr_lib::exports::transport::session::counters::session_inbox_drop_count() as u64,
            session_unknown: hopr_lib::exports::transport::session::counters::session_unknown_data_drop_count() as u64,
            routing_failures: hopr_lib::exports::transport::session::counters::routing_resolution_failure_count()
                as u64,
        }
    }

    /// Counter deltas since `self` was taken.
    fn since(&self) -> Self {
        let now = Self::now();
        Self {
            decode_timeout: now.decode_timeout - self.decode_timeout,
            encode_timeout: now.encode_timeout - self.encode_timeout,
            session_inbox: now.session_inbox - self.session_inbox,
            session_unknown: now.session_unknown - self.session_unknown,
            routing_failures: now.routing_failures - self.routing_failures,
        }
    }

    fn print(&self) {
        println!(
            " drops: decode_timeout {}  encode_timeout {}  session_inbox {}  unknown_session {}  routing_failures {}",
            self.decode_timeout, self.encode_timeout, self.session_inbox, self.session_unknown, self.routing_failures,
        );
    }
}

async fn open_fan_in_channels(cluster: &FanInClusterGuard) -> anyhow::Result<()> {
    let funding = CHANNEL_FUNDING.parse::<HoprBalance>()?;
    let relay = &cluster.relays[0];

    macro_rules! open_chan {
        ($from:expr, $to:expr) => {{
            IncentiveChannelOperations::open_channel(&*$from.instance, $to.instance.identity().node_address, funding)
                .await
                .context("opening channel must succeed")?;
        }};
    }

    for entry in &cluster.entries {
        open_chan!(entry, relay);
        open_chan!(relay, entry);
    }
    open_chan!(relay, cluster.exit);
    open_chan!(cluster.exit, relay);

    // Every node must see every channel before a session opens. A fixed sleep is not enough on a
    // loaded machine: a session opened while the exit lacks a route to its entry never recovers.
    let expected = 2 * cluster.entries.len() + 2;
    let chain_info = cluster.chain_client.query_chain_info().await?;
    let deadline = tokio::time::Instant::now() + chain_propagation_delay(&chain_info) * 12;
    let observers = cluster
        .entries
        .iter()
        .map(|e| e.inner().chain_api().clone())
        .chain([cluster.exit.inner().chain_api().clone()])
        .collect::<Vec<_>>();
    for chain in observers {
        loop {
            let open = chain
                .stream_channels(ChannelSelector::default())?
                .filter(|c| futures::future::ready(c.status == ChannelStatus::Open))
                .count()
                .await;
            if open >= expected {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "channel view did not converge: {open}/{expected} open channels"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(())
}

/// SURB balancer the gnosis_vpn client builds for its main (WireGuard) session.
///
/// Source: `gnosis_vpn-lib/src/connection/options.rs` in the gnosis client (`SurbBalancing::default().main`
/// = 10 MB buffer, 16 Mbit/s upstream; `to_surb_balancer_config`). The client ramps up from a smaller
/// ping tier over 20 s; the main tier is what a saturated session runs at.
fn gnosis_vpn_main_surb_balancer() -> SurbBalancerConfig {
    const BUFFER_BYTES: u64 = 10_000_000;
    const UPSTREAM_BITS_PER_SEC: u64 = 16_000_000;
    SurbBalancerConfig {
        target_surb_buffer_size: BUFFER_BYTES / SESSION_MTU as u64,
        max_surbs_per_sec: UPSTREAM_BITS_PER_SEC / (8 * SURB_SIZE as u64),
        ..Default::default()
    }
}

/// Opens the session the gnosis_vpn client opens for its main (WireGuard) tunnel: one hop each way,
/// `Segmentation | NoDelay` (the exit's rate limiter stays on), a maxed-out SURB count per packet and
/// the robust flow-control profile (`connection/up/runner.rs`, `open_spliced_wg_session`).
async fn connect_session(cluster: &FanInClusterGuard, entry: usize) -> anyhow::Result<HoprSession> {
    let (session, _) = tokio::time::timeout(
        Duration::from_secs(120),
        cluster.entries[entry].inner().connect_to(
            cluster.exit.address(),
            SessionTarget::UdpStream(SealedHost::Plain(IpOrHost::from_str(":0")?)),
            HoprSessionClientConfig {
                forward_path: 1usize.try_into()?,
                return_path: 1usize.try_into()?,
                capabilities: SessionCapability::Segmentation | SessionCapability::NoDelay,
                pseudonym: None,
                surb_management: Some(gnosis_vpn_main_surb_balancer()),
                max_surbs_per_data_packet: PACKET_PAYLOAD_SIZE / SURB_SIZE,
                flow_control: Some(FlowControlConfig::robust()),
                max_frames_behind_gap: None,
            },
        ),
    )
    .await
    .context("session connection timed out after 120s")??;
    Ok(session)
}

/// Boots `clients` entries, one relay and a [`DownloadServer`] exit, opens one session per client
/// and records what each client receives for `duration`.
async fn run_download_ladder(clients: usize, duration: Duration) -> anyhow::Result<(DownloadSeries, Arc<AtomicU64>)> {
    // Taken before anything boots: the SURB buffers of late sessions fill during setup, which is
    // where their SURB-carrying keep-alives get lost, so a baseline after setup would miss it.
    let counters = PipelineCounters::now();
    let (server, exit_written) = DownloadServer::new();
    let entry_cfg = TestNodeConfig {
        win_prob: PIZ_PALU_PROD_WIN_PROB,
        idle_timeout_ms: 30_000,
        ..Default::default()
    };
    let cluster = build_fan_in_cluster(
        vec![entry_cfg; clients],
        vec![TestNodeConfig::with_probability(PIZ_PALU_PROD_WIN_PROB)],
        TestNodeConfig {
            win_prob: PIZ_PALU_PROD_WIN_PROB,
            idle_timeout_ms: 30_000,
            ..Default::default()
        },
        server,
        build_piz_palu_prod_blokli_client(),
    )
    .await?;
    open_fan_in_channels(&cluster).await?;

    let received: Vec<Arc<AtomicU64>> = (0..clients).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut readers = Vec::with_capacity(clients);
    for (i, counter) in received.iter().enumerate() {
        let mut session = connect_session(&cluster, i).await?;
        let counter = counter.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n) = session.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                counter.fetch_add(n as u64, Ordering::Relaxed);
            }
        }));
    }

    print!("  setup:");
    counters.since().print();
    let mut windows = vec![Vec::new(); clients];
    let mut last = vec![0u64; clients];
    let mut ticker = tokio::time::interval(SAMPLE);
    ticker.tick().await;
    for _ in 0..(duration.as_secs() / SAMPLE.as_secs()) {
        ticker.tick().await;
        for (i, counter) in received.iter().enumerate() {
            let now = counter.load(Ordering::Relaxed);
            windows[i].push(now - last[i]);
            last[i] = now;
        }
    }
    readers.iter().for_each(|r| r.abort());
    print!("  whole run:");
    counters.since().print();
    Ok((DownloadSeries { windows }, exit_written))
}

/// Contract: a session that is open and whose exit has data queued must keep receiving. No client
/// may sit at zero for [`MAX_STALL_WINDOWS`] seconds, whether or not its siblings are receiving.
const MAX_STALL_WINDOWS: usize = 5;

#[rstest]
#[case(2)]
#[case(4)]
#[case(7)]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT)]
#[serial]
#[ignore = "slow: requires cluster bootstrap (60-120 s); run with --run-ignored"]
async fn exit_should_not_starve_a_session_when_clients_download_concurrently(
    #[case] clients: usize,
) -> anyhow::Result<()> {
    let (series, exit_written) = run_download_ladder(clients, Duration::from_secs(40)).await?;
    series.print(&format!("{clients} clients, 1 shared relay"));
    println!(
        "exit wrote {} KiB into sessions",
        exit_written.load(Ordering::Relaxed) / 1024
    );

    let stalls: Vec<(usize, usize)> = (0..clients)
        .map(|i| (i, series.longest_stall(i)))
        .filter(|(_, stall)| *stall >= MAX_STALL_WINDOWS)
        .collect();
    anyhow::ensure!(
        stalls.is_empty(),
        "sessions stalled for {MAX_STALL_WINDOWS}s or more (client, zero-windows): {stalls:?}"
    );
    Ok(())
}
