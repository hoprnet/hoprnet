use std::{convert::identity, ops::Div, str::FromStr, sync::Arc, time::Duration};

use anyhow::Context as _;
use futures::{SinkExt as _, StreamExt as _};
use futures_time::future::FutureExt as _;
use hex_literal::hex;
use hopr_chain_connector::{
    BlockchainConnectorConfig,
    api::DeployedSafe,
    blokli_client::BlokliQueryClient,
    create_trustful_hopr_blokli_connector,
    testing::{BlokliTestClient, BlokliTestStateBuilder, FullStateEmulator},
};
use rand::seq::{IteratorRandom, SliceRandom};
use rstest::fixture;
use tokio::time::sleep;
use tracing::info;

#[cfg(feature = "explicit-path")]
#[allow(deprecated)]
use crate::HoprSessionClientExplicitPathConfig;
use crate::{
    HopRouting, HoprSessionClientConfig, SessionCapabilities, SurbBalancerConfig,
    api::{
        network::NetworkView,
        node::{
            HasChainApi, HasExitIncentivization, HasNetworkView, HoprNodeOperations, HoprSessionClientOperations,
            HoprState, IncentiveChannelOperations, PixDepositData, PixEvent,
        },
        types::{
            crypto::{
                keypairs::Keypair,
                prelude::{ChainKeypair, OffchainKeypair},
            },
            internal::prelude::{ChannelEntry, ChannelStatus, WinningProbability},
            primitive::prelude::{Address, HoprBalance, XDaiBalance},
        },
    },
    config::TransitLatencyConfig,
    exports::{
        network::types::prelude::{IpOrHost, SealedHost},
        transport::{HoprSession, SessionCapability, SessionTarget},
    },
    testing::{
        TestingConnector,
        dummies::EchoServer,
        hopr::{ChannelGuard, NodeSafeConfig, TestedHopr, create_hopr_instance_config},
    },
};

/// Estimated time for on-chain state to propagate across all nodes.
///
/// In the Blokli test mock, `expected_block_time` is a nominal value (e.g. 5s)
/// that doesn't reflect actual mock processing speed (controlled by `tx_simulation_delay`).
/// We use `expected_block_time + 2s` as a reasonable upper bound that accounts for
/// coverage instrumentation overhead without being tied to the unrealistic
/// `finality * expected_block_time` product.
pub fn chain_propagation_delay(chain_info: &hopr_chain_connector::blokli_client::types::ChainInfo) -> Duration {
    let block_time_secs = chain_info.expected_block_time.0.parse::<u64>().unwrap_or(5);
    Duration::from_secs(block_time_secs + 2)
}

/// A guard that holds a reference to the cluster and ensures exclusive access
pub struct ClusterGuard {
    pub cluster: Vec<TestedHopr>,
    pub chain_client: BlokliTestClient<FullStateEmulator>,
    /// Aggregate bytes received by all EchoServer sessions across every cluster node.
    /// Incremented progressively as bytes arrive — suitable for throughput sampling.
    pub echo_received: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl std::ops::Deref for ClusterGuard {
    type Target = Vec<TestedHopr>;

    fn deref(&self) -> &Self::Target {
        &self.cluster
    }
}

impl ClusterGuard {
    /// Size of the cluster.
    pub fn size(&self) -> usize {
        self.cluster.len()
    }

    /// Get oracle ticket price from the chain
    pub async fn get_oracle_ticket_price(&self) -> anyhow::Result<HoprBalance> {
        Ok(self.chain_client.query_chain_info().await?.ticket_price.0.parse()?)
    }

    /// Update winning probability
    pub async fn update_winning_probability(&self, new_prob: f64) -> anyhow::Result<()> {
        tracing::debug!(new_prob, "updating winning probability");
        self.chain_client.update_price_and_win_prob(None, Some(new_prob));
        Ok(())
    }

    /// Open channels for a list of paths.
    ///
    /// Each entry in `paths` is a slice of nodes defining a channel path.
    /// Returns a `ChannelGuard` per path, in the same order.
    pub async fn open_channels(
        &self,
        paths: &[&[&TestedHopr]],
        funding_amount: HoprBalance,
    ) -> anyhow::Result<Vec<ChannelGuard>> {
        let mut guards = Vec::with_capacity(paths.len());
        for path in paths {
            guards.push(
                ChannelGuard::try_open_channels_for_path(
                    path.iter().map(|n| n.instance.clone()).collect::<Vec<_>>(),
                    funding_amount,
                )
                .await?,
            );
        }

        let chain_info = self.chain_client.query_chain_info().await?;
        sleep(chain_propagation_delay(&chain_info)).await;

        Ok(guards)
    }

    /// Polls the network graph on `observer` until it sees at least `expected_channels`
    /// edges with non-zero balance, or until `timeout` expires.
    ///
    /// This replaces fixed-duration sleeps after channel opening: instead of guessing
    /// how long chain propagation takes, we actively check the graph state.
    pub async fn wait_for_channel_graph(
        &self,
        observer: &TestedHopr,
        expected_channels: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let channels: Vec<ChannelEntry> = {
                use crate::api::{chain::ChainReadChannelOperations, node::HasChainApi};
                match observer
                    .inner()
                    .chain_api()
                    .stream_channels(crate::api::chain::ChannelSelector::default())
                {
                    Ok(stream) => stream.collect().await,
                    Err(_) => vec![],
                }
            };

            let open_count = channels.iter().filter(|c| c.status == ChannelStatus::Open).count();

            if open_count >= expected_channels {
                tracing::info!(open_count, expected_channels, "channel graph converged");
                return Ok(());
            }

            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "channel graph did not converge: {open_count}/{expected_channels} open channels after {timeout:?}"
                );
            }

            tracing::trace!(open_count, expected_channels, "waiting for channel graph convergence");
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// Create a session between the first and last nodes in the path.
    ///
    /// Channels must already be open before calling this method.
    pub async fn create_session(&self, path: &[&TestedHopr]) -> anyhow::Result<HoprSession> {
        self.create_session_with(path, Default::default(), Some(SurbBalancerConfig::default()))
            .await
    }

    /// Create a session with explicit capability and SURB-management configuration.
    ///
    /// `capabilities` controls session-level flags such as `SessionCapability::NoRateControl`.
    /// `surb_management` sets the SURB balancer config (`None` disables the balancer).
    ///
    /// Channels must already be open before calling this method.
    pub async fn create_session_with(
        &self,
        path: &[&TestedHopr],
        capabilities: SessionCapabilities,
        surb_management: Option<SurbBalancerConfig>,
    ) -> anyhow::Result<HoprSession> {
        debug_assert!(path.len() >= 2, "path must contain at least source and destination");

        let chain_info = self.chain_client.query_chain_info().await?;
        // Session establishment retries internally with ~20s per attempt.
        // Use 9x propagation delay (~63s) to allow at least 3 retry cycles,
        // which is needed under coverage instrumentation overhead and when
        // smaller clusters start faster but still need warmup time.
        let timeout = chain_propagation_delay(&chain_info) * 9;

        let ip = IpOrHost::from_str(":0")?;
        let routing = HopRouting::try_from(path.len() - 2)?;
        let session_result = path[0]
            .inner()
            .connect_to(
                path[path.len() - 1].address(),
                SessionTarget::UdpStream(SealedHost::Plain(ip)),
                HoprSessionClientConfig {
                    forward_path: routing,
                    return_path: routing,
                    capabilities,
                    pseudonym: None,
                    pix_pool: Default::default(),
                    surb_management,
                    max_surbs_per_data_packet: 1,
                    flow_control: None,
                    max_frame_age: None,
                    max_frames_behind_gap: None,
                },
            )
            .timeout(futures_time::time::Duration::from(timeout))
            .await;

        match session_result {
            Ok(Ok((session, _configurator))) => Ok(session),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(anyhow::anyhow!("Session opening timed out after {timeout:?}")),
        }
    }

    /// Create a session between the first and last nodes in the path using explicit intermediate nodes.
    ///
    /// Channels must already be open before calling this method.
    #[cfg(feature = "explicit-path")]
    #[allow(deprecated)]
    pub async fn create_session_with_explicit_path(&self, path: &[&TestedHopr]) -> anyhow::Result<HoprSession> {
        debug_assert!(path.len() >= 2, "path must contain at least source and destination");

        let chain_info = self.chain_client.query_chain_info().await?;
        let timeout = chain_propagation_delay(&chain_info) * 9;

        let ip = IpOrHost::from_str(":0")?;
        let forward_path = path[1..path.len() - 1]
            .iter()
            .map(|node| {
                crate::peer_id_to_offchain_key(&node.peer_id())
                    .map(crate::api::types::internal::NodeId::from)
                    .map_err(anyhow::Error::from)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut return_path = forward_path.clone();
        return_path.reverse();

        let session_result = path[0]
            .inner()
            .connect_to_using_explicit_path(
                path[path.len() - 1].address(),
                SessionTarget::UdpStream(SealedHost::Plain(ip)),
                HoprSessionClientExplicitPathConfig {
                    forward_path,
                    return_path,
                    capabilities: Default::default(),
                    pseudonym: None,
                    surb_management: Some(SurbBalancerConfig::default()),
                    max_surbs_per_data_packet: 1,
                    flow_control: None,
                    max_frame_age: None,
                    max_frames_behind_gap: None,
                    pix_pool: Default::default(),
                },
            )
            .timeout(futures_time::time::Duration::from(timeout))
            .await;

        match session_result {
            Ok(Ok((session, _configurator))) => Ok(session),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(anyhow::anyhow!("Session opening timed out after {timeout:?}")),
        }
    }

    pub fn sample_nodes<const N: usize>(&self) -> [&TestedHopr; N] {
        assert!(N <= self.size(), "Requested count exceeds {}", self.size());

        let mut res = self.cluster.iter().sample(&mut rand::rng(), N);

        res.shuffle(&mut rand::rng());

        res.try_into().unwrap()
    }

    pub fn sample_nodes_with_win_prob_1<const N: usize>(&self) -> [&TestedHopr; N] {
        assert!(N <= self.size(), "Requested count {N} exceeds {}", self.size());

        let mut res = self
            .cluster
            .iter()
            .filter(|&n| {
                n.config()
                    .protocol
                    .packet
                    .codec
                    .outgoing_win_prob
                    .is_some_and(|p| p.as_f64() > 0.99)
            })
            .sample(&mut rand::rng(), N);

        res.shuffle(&mut rand::rng());

        res.try_into()
            .unwrap_or_else(|_| panic!("cannot find {N} nodes with win prob 1.0"))
    }

    pub fn sample_nodes_with_lower_win_prob<const N: usize>(&self) -> [&TestedHopr; N] {
        assert!(N <= self.size(), "Requested count {N} exceeds {}", self.size());

        let mut res = self
            .cluster
            .iter()
            .filter(|&n| {
                n.config()
                    .protocol
                    .packet
                    .codec
                    .outgoing_win_prob
                    .is_some_and(|p| p.as_f64() < 0.99)
            })
            .sample(&mut rand::rng(), N);

        res.shuffle(&mut rand::rng());

        res.try_into()
            .unwrap_or_else(|_| panic!("cannot find {N} nodes with win prob < 0.99"))
    }

    pub fn sample_nodes_with_win_prob_1_intermediaries<const N: usize>(&self) -> [&TestedHopr; N] {
        assert!(N <= self.size(), "Requested count {N} exceeds {}", self.size());
        assert!(N > 2, "N must be greater than 2 to have intermediaries");

        let win_prob_lower = self.sample_nodes_with_lower_win_prob::<2>();
        let mut res = self
            .cluster
            .iter()
            .filter(|&n| {
                n.config()
                    .protocol
                    .packet
                    .codec
                    .outgoing_win_prob
                    .is_some_and(|p| p.as_f64() > 0.99)
            })
            .sample(&mut rand::rng(), N - 2);

        res.shuffle(&mut rand::rng());

        res.insert(0, win_prob_lower[0]);
        res.push(win_prob_lower[1]);

        res.try_into()
            .unwrap_or_else(|_| panic!("cannot find sufficient number of nodes"))
    }

    pub fn sample_nodes_with_lower_win_prob_intermediaries<const N: usize>(&self) -> [&TestedHopr; N] {
        assert!(N <= self.size(), "Requested count {N} exceeds {}", self.size());
        assert!(N > 2, "N must be greater than 2 to have intermediaries");

        let win_prob_1 = self.sample_nodes_with_win_prob_1::<2>();
        let mut res = self
            .cluster
            .iter()
            .filter(|&n| {
                n.config()
                    .protocol
                    .packet
                    .codec
                    .outgoing_win_prob
                    .is_some_and(|p| p.as_f64() < 0.99)
            })
            .sample(&mut rand::rng(), N - 2);

        res.shuffle(&mut rand::rng());

        res.insert(0, win_prob_1[0]);
        res.push(win_prob_1[1]);

        res.try_into().expect("cannot find sufficient number of nodes")
    }
}

pub const SWARM_N: usize = 9;

/// Global per-test timeout.
///
/// Coverage instrumentation adds ~2-3x overhead, so we double the timeout
/// when running under `cargo llvm-cov` (which sets `cfg(coverage)`).
#[allow(unexpected_cfgs)]
pub const TEST_GLOBAL_TIMEOUT: Duration = if cfg!(coverage) {
    Duration::from_mins(8)
} else {
    Duration::from_mins(4)
};

/// Fraction of [`TEST_GLOBAL_TIMEOUT`] that a single convergence wait may consume.
///
/// A quarter: a test performs one or two waits on top of cluster bootstrap, so this leaves ample
/// outer budget while giving each wait real headroom. Convergence takes well under 20 s on an idle
/// machine, so this still fails fast on a genuine hang rather than running to the outer timeout —
/// but it no longer loses to ordinary runner contention, which the previous fixed 60 s did.
const CONVERGENCE_BUDGET_FRACTION: u32 = 4;

/// Interval between convergence probes.
const CONVERGENCE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Time a single [`wait_for_convergence`] call may spend before giving up.
///
/// Derived from [`TEST_GLOBAL_TIMEOUT`] rather than hardcoded, so it scales with coverage
/// instrumentation instead of silently keeping a fixed budget while the outer timeout doubles.
pub fn convergence_budget() -> Duration {
    TEST_GLOBAL_TIMEOUT / CONVERGENCE_BUDGET_FRACTION
}

/// Outcome of one convergence probe.
pub enum Probe<T> {
    /// Converged; stop polling and yield this.
    Ready(T),
    /// Not yet converged, described for the failure message. Keep polling.
    Pending(String),
}

/// Polls `probe` until it reports convergence or [`convergence_budget`] expires.
///
/// `probe` returns `Ok(Probe::Ready)` once converged and `Ok(Probe::Pending(state))` while it is
/// still settling; on expiry the error carries `what`, the elapsed time and that last observed
/// state, since a bare boolean cannot distinguish "converged slowly" from "never converged" — which
/// is exactly what a CI log needs to be diagnosable without a re-run.
///
/// An `Err` from `probe` is a *hard* failure (a broken API call, say) and propagates immediately:
/// retrying it until the budget expires would only turn a clear error into a timeout.
pub async fn wait_for_convergence<T, F, Fut>(what: &str, mut probe: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Probe<T>>>,
{
    let budget = convergence_budget();
    let started = tokio::time::Instant::now();
    let deadline = started + budget;
    let mut observed = "<never probed>".to_string();

    while let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) {
        // Bound the probe itself: an unbounded `probe().await` that blocks would sail past the
        // budget and only stop at the outer test timeout, which is what this helper exists to avoid.
        match tokio::time::timeout_at(deadline, probe()).await {
            Ok(result) => match result? {
                Probe::Ready(converged) => return Ok(converged),
                Probe::Pending(state) => observed = state,
            },
            Err(_) => {
                observed = format!("{observed} (probe still running at the deadline)");
                break;
            }
        }

        tracing::trace!(what, ?budget, elapsed = ?started.elapsed(), "waiting for convergence");
        // Never sleep past the deadline, or the next probe would start after the budget expired.
        sleep(CONVERGENCE_POLL_INTERVAL.min(remaining)).await;
    }

    anyhow::bail!(
        "{what} did not converge within {budget:?} (elapsed {:?}); last observed: {observed}",
        started.elapsed(),
    )
}

lazy_static::lazy_static! {
    pub static ref NODE_CHAIN_KEYS: Vec<ChainKeypair> = vec![
        ChainKeypair::from_secret(&hex!("76a4edbc3f595d4d07671779a0055e30b2b8477ecfd5d23c37afd7b5aa83781d")).unwrap(),
        ChainKeypair::from_secret(&hex!("c90f09e849aa512be3dd007452977e32c7cfdc1e3de1a62bd92ba6592bcc9e90")).unwrap(),
        ChainKeypair::from_secret(&hex!("40d4749a620d1a4278d030a3153b5b94d6fcd4f9677f6ce8e37e6ebb1987ad53")).unwrap(),
        ChainKeypair::from_secret(&hex!("e539f1ac48270be4e84b6acfe35252df5e141a29b50ddb07b50670271bb574ee")).unwrap(),
        ChainKeypair::from_secret(&hex!("9ab557eb14d8b081c7e1750eb87407d8c421aa79bdeb420f38980829e7dbf936")).unwrap(),
        ChainKeypair::from_secret(&hex!("afba85b6cf1433e22d257f4ae2ef8e74317c4e18482e90e841abb77e3331ad58")).unwrap(),
        ChainKeypair::from_secret(&hex!("4ba798854868f7f77975019ef5a3a89c6518a7ff5b1ac5b39f9ebb619b0f17da")).unwrap(),
        ChainKeypair::from_secret(&hex!("5a4a67919f3b1bd09de351056a9cfd82054092648c4658e36621a46870a44c77")).unwrap(),
        ChainKeypair::from_secret(&hex!("73680d318cca7f0a6280c21daee02cc13ba988b0de9be5d333bbc19003d1f86b")).unwrap(),
    ];
    pub static ref NODE_OFFCHAIN_KEYS: Vec<OffchainKeypair> = vec![
        OffchainKeypair::from_secret(&hex!("71bf1f42ebbfcd89c3e197a3fd7cda79b92499e509b6fefa0fe44d02821d146a")).unwrap(),
        OffchainKeypair::from_secret(&hex!("c3659450e994f3ad086373440e4e7070629a1bfbd555387237ccb28d17acbfc8")).unwrap(),
        OffchainKeypair::from_secret(&hex!("4a14c5aeb53629a2dd45058a8d233f24dd90192189e8200a1e5f10069868f963")).unwrap(),
        OffchainKeypair::from_secret(&hex!("8c1edcdebfe508031e4124168bb4a133180e8ee68207a7946fcdc4ad0068ef0d")).unwrap(),
        OffchainKeypair::from_secret(&hex!("6075c595103667537c33cdb954e3e5189921cab942e5fc0ba9ec27fe6d7787d1")).unwrap(),
        OffchainKeypair::from_secret(&hex!("ca45a38bed988daadcebd5333abcbfd0dbb2ae5ed1917dbab8cd932970ba6b9b")).unwrap(),
        OffchainKeypair::from_secret(&hex!("7dddac7f5873d416e837a51351cc776b94799c7953ba9ab8d8541825fc342e94")).unwrap(),
        OffchainKeypair::from_secret(&hex!("dd5e0e05aea4c6a6b120e635be806b9c118123ab64f30b4210e9568a1272f617")).unwrap(),
        OffchainKeypair::from_secret(&hex!("7c8fca94af22557421b5e4ee8a4532a77b4ee2ce5c15b410825ffe7b5b60462d")).unwrap(),
    ];
    // (Safe address, Module address)
    pub static ref NODE_SAFES_MODULES: Vec<(Address, Address)> = vec![
        ("7e641055ee5427572aafb1de11b56f0472f3af47".parse().unwrap(), "cd4d1e4c3a9acf604e6715d14cae64a165a381ec".parse().unwrap()),
        ("e4d759ab6e1c57d5cc0b271c0bf5fa5137bcefd9".parse().unwrap(), "6fb8f33c1ac1a1c56a959680e8a14d918cbb2be7".parse().unwrap()),
        ("1f835eb942f39dfac4c007bea41ce547de404f02".parse().unwrap(), "093364b60d2b4083958d779a6368ad3559985e38".parse().unwrap()),
        ("65fec51266c3e5da55792d1a7a0700a5b246efe8".parse().unwrap(), "bbf4d38bfb0c80641a57937c44fcc42aa01c77bd".parse().unwrap()),
        ("5af6633066297f257f0438f3d7a8c411ff7c823d".parse().unwrap(), "fa3a4eec4ea7c8404e2cd686a5842a0040fe5c67".parse().unwrap()),
        ("5e99bb000c2a615e98ee5e9c1128e14b563ff497".parse().unwrap(), "0e536c87591767655f842025b5d5e2d178aade92".parse().unwrap()),
        ("70416f2ad90b7773919bd3a822c7bb7d92b42b2f".parse().unwrap(), "3431fcd4ad1ed1ff4906069bb34279a3fd8145bc".parse().unwrap()),
        ("a3d811f7efe65fcd10b7b97ce9bf85429ef657f1".parse().unwrap(), "0ad7675c28f93a161e4b2815326af7f0e866a14e".parse().unwrap()),
        ("5eb2888c6184d9bea2d7a3ab478845b9aa5c812b".parse().unwrap(), "d8ede85de102862e2311d23263342730db18a770".parse().unwrap()),
    ];
}

pub const INITIAL_SAFE_NATIVE: u64 = 1;
pub const INITIAL_SAFE_TOKEN: u64 = 90000;
pub const INITIAL_NODE_NATIVE: u64 = 1;
pub const INITIAL_NODE_TOKEN: u64 = 10;
pub const DEFAULT_SAFE_ALLOWANCE: u128 = 1_000_000_000_000_u128;
pub const MINIMUM_INCOMING_WIN_PROB: f64 = 0.2;

/// Set the mixer delay range to a low value so tests don't stall on mixing latency.
/// Must be called before any tokio runtime is created (safe via `Once`).
static INIT_TEST_ENV: std::sync::Once = std::sync::Once::new();

/// Outgoing win probability for stress test nodes (0.1% — realistic for a production network).
///
/// At this probability each winning ticket is worth `ticket_price / STRESS_WIN_PROB = 2000 wxHOPR`.
/// Expected wins per 7811 packets (5 MB) ≈ 7.8, so the channel only needs to reserve ~15 600 wxHOPR
/// in total — well within the `STRESS_INITIAL_SAFE_TOKEN` channel budget.
pub const STRESS_WIN_PROB: f64 = 0.001;

/// Safe balance seeded for each stress-test node (20 M wxHOPR).
///
/// Stress runs open 1 M wxHOPR channels to cover both data tickets AND SURB echo
/// tickets on the return path.  For a 100 MB run at `STRESS_WIN_PROB = 0.001`:
///   • ~175 000 data packets → 175 expected wins × 2 000 wxHOPR ≈ 350 000 wxHOPR forward
///   • ~175 000 SURB echo packets on return path → same 350 000 wxHOPR return
/// Per channel budget needed ≈ 700 000 wxHOPR; 1 M gives ~1.4× margin.
/// A 5-node full-mesh cluster needs 4 outgoing channels × 1 M = 4 M per safe;
/// the 20 M balance gives 5× headroom for path-selection variability and overhead.
/// The production fixture (`INITIAL_SAFE_TOKEN = 1 000`) stays small for assertion tests.
pub const STRESS_INITIAL_SAFE_TOKEN: u64 = 20_000_000;

/// Per-node configuration for test clusters.
#[derive(Debug, Clone)]
pub struct TestNodeConfig {
    /// Outgoing winning probability for this node.
    pub win_prob: f64,
    /// Optional PIX session config for incoming sessions on this node (Exit side).
    pub incoming_pix_config: Option<crate::exports::transport::session::IncomingSessionPixConfig>,
    /// Session idle timeout in milliseconds (default 2500).
    pub idle_timeout_ms: u64,
    /// Optional PIX global config override (num_ssa_parts, ssa_part_size).
    /// When set, configures the transport-level SsaShareGenerator dimensions, which is what
    /// every PIX Session on this node announces — the dimensions are not per-Session.
    pub pix_global_config: Option<crate::exports::transport::config::PixGlobalConfig>,
    /// Optional simulated transit latency for this node's packet forwarder.
    ///
    /// When `Some`, each packet forwarded by this node is held for a
    /// Gaussian-jittered FIFO delay (see [`TransitLatencyConfig`]) — simulating
    /// WAN-link latency in a local cluster.  `None` (the default) means no extra delay.
    pub transit_latency: Option<TransitLatencyConfig>,
    /// Optional packet-pipeline concurrency override for this node.
    ///
    /// `None` (the default) uses the CPU-derived defaults. Set it to pin a node's decode/encode
    /// concurrency — e.g. `input_concurrency = Some(1)` to reproduce the pre-fix collapse.
    pub pipeline: Option<crate::exports::transport::protocol::PacketPipelineConfig>,
    /// The Exit's SURB-level notification period, or `None` to disable the notification.
    ///
    /// Defaults to `None`, which disables EXIT→ENTRY SURB level notifications: with a period shorter
    /// than `idle_timeout` each notification resets the moka TTI and breaks session expiration tests.
    /// This is the override for tests that need the Exit's keep-alive stream to actually run.
    pub surb_balance_notify_period: Option<Duration>,
    /// The delay between this node's Session establishment retries, or `None` for the default.
    pub establish_retry_timeout: Option<Duration>,
    /// Host the node listens on and announces (default `127.0.0.1`); the cluster assigns the port.
    pub host: crate::config::HostType,
}

impl Default for TestNodeConfig {
    fn default() -> Self {
        Self {
            win_prob: 1.0,
            incoming_pix_config: None,
            idle_timeout_ms: 2500,
            pix_global_config: None,
            transit_latency: None,
            pipeline: None,
            surb_balance_notify_period: None,
            establish_retry_timeout: None,
            host: crate::config::HostType::default(),
        }
    }
}

impl TestNodeConfig {
    pub fn with_probability(win_prob: f64) -> Self {
        Self {
            win_prob,
            ..Self::default()
        }
    }
}

/// Generates configs with alternating win probabilities (even=1.0, odd=MINIMUM_INCOMING_WIN_PROB).
fn alternating_configs(n: usize) -> Vec<TestNodeConfig> {
    (0..n)
        .map(|i| {
            if i % 2 != 0 {
                TestNodeConfig::with_probability(MINIMUM_INCOMING_WIN_PROB)
            } else {
                TestNodeConfig::default()
            }
        })
        .collect()
}

pub fn build_blokli_client() -> BlokliTestClient<FullStateEmulator> {
    build_blokli_client_impl(INITIAL_SAFE_TOKEN, MINIMUM_INCOMING_WIN_PROB)
}

fn build_stress_blokli_client() -> BlokliTestClient<FullStateEmulator> {
    build_blokli_client_impl(STRESS_INITIAL_SAFE_TOKEN, STRESS_WIN_PROB)
}

fn build_blokli_client_impl(initial_safe_token: u64, min_win_prob: f64) -> BlokliTestClient<FullStateEmulator> {
    BlokliTestStateBuilder::default()
        .with_hopr_network_chain_info("anvil-localhost")
        .with_balances(
            NODE_CHAIN_KEYS
                .iter()
                .map(|c| (c.public().to_address(), XDaiBalance::new_base(INITIAL_NODE_NATIVE))),
        )
        .with_balances(
            NODE_CHAIN_KEYS
                .iter()
                .map(|c| (c.public().to_address(), HoprBalance::new_base(INITIAL_NODE_TOKEN))),
        )
        .with_balances(
            NODE_SAFES_MODULES
                .iter()
                .map(|&(safe_addr, _)| (safe_addr, XDaiBalance::new_base(INITIAL_SAFE_NATIVE))),
        )
        .with_balances(
            NODE_SAFES_MODULES
                .iter()
                .map(|&(safe_addr, _)| (safe_addr, HoprBalance::new_base(initial_safe_token))),
        )
        .with_safe_allowances(
            NODE_SAFES_MODULES
                .iter()
                .map(|&(safe_addr, _)| (safe_addr, HoprBalance::new_base(DEFAULT_SAFE_ALLOWANCE))),
        )
        .with_deployed_safes(NODE_SAFES_MODULES.iter().zip(NODE_CHAIN_KEYS.iter()).map(
            |((safe_address, module_address), chain_key)| DeployedSafe {
                address: *safe_address,
                owners: vec![chain_key.public().to_address()],
                module: *module_address,
                registered_nodes: vec![],
                deployer: chain_key.public().to_address(),
            },
        ))
        .with_minimum_win_prob(WinningProbability::try_from(min_win_prob).unwrap())
        .with_ticket_price(HoprBalance::new_base(1))
        .with_closure_grace_period(Duration::ZERO)
        .build_dynamic_client(Address::default()) // Placeholder module address, to be filled in later
        .with_tx_simulation_delay(Duration::from_millis(100))
}

#[fixture]
#[once]
pub fn size_2_cluster_fixture() -> ClusterGuard {
    cluster_fixture(alternating_configs(2))
}

#[fixture]
#[once]
pub fn size_3_cluster_fixture() -> ClusterGuard {
    cluster_fixture(alternating_configs(3))
}

#[fixture]
#[once]
pub fn size_5_cluster_fixture() -> ClusterGuard {
    cluster_fixture(alternating_configs(5))
}

/// Creates a stress-test cluster with `n` nodes each configured with `win_prob`.
///
/// Unlike [`cluster_fixture`], this uses a dedicated chain client seeded with
/// [`STRESS_INITIAL_SAFE_TOKEN`] (1 M wxHOPR per safe) and a network-level minimum
/// win probability of [`STRESS_WIN_PROB`] so that each channel can sustain the high
/// face-value tickets that very low win-probability produces without exhausting
/// before the workload completes.
pub fn stress_cluster_fixture(win_prob: f64, n: usize) -> ClusterGuard {
    cluster_fixture_inner(
        vec![TestNodeConfig::with_probability(win_prob); n],
        build_stress_blokli_client(),
        EchoMode::CountOnly,
    )
}

/// Creates a stress-test cluster with simulated transit latency on every node.
///
/// Identical to [`stress_cluster_fixture`] but sets `transit_latency` on every
/// node so the packet forwarder injects a Gaussian-jittered FIFO delay — simulating
/// a WAN link (e.g. mean=50ms, std_dev=5ms) in a local cluster.
/// [`stress_cluster_fixture`] with explicit per-node configs (stress funding + `CountOnly` echo).
///
/// Lets a test set a per-node [`TestNodeConfig::pipeline`] override (e.g. pin `input_concurrency`)
/// while keeping the high-volume stress chain funding. Each config's `win_prob` should be set to
/// [`STRESS_WIN_PROB`] to match the stress chain client.
pub fn stress_cluster_fixture_with_configs(configs: Vec<TestNodeConfig>) -> ClusterGuard {
    cluster_fixture_inner(configs, build_stress_blokli_client(), EchoMode::CountOnly)
}

pub fn stress_cluster_fixture_with_latency(win_prob: f64, n: usize, latency: TransitLatencyConfig) -> ClusterGuard {
    let configs = vec![
        TestNodeConfig {
            win_prob,
            transit_latency: Some(latency),
            ..TestNodeConfig::default()
        };
        n
    ];
    cluster_fixture_inner(configs, build_stress_blokli_client(), EchoMode::CountOnly)
}

#[fixture]
pub fn cluster_fixture(#[default(vec![TestNodeConfig::default(); 3])] configs: Vec<TestNodeConfig>) -> ClusterGuard {
    cluster_fixture_inner(configs, build_blokli_client(), EchoMode::Echo)
}

/// What the per-node [`EchoServer`] does with the bytes it receives.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum EchoMode {
    /// Tally received bytes *and* write them back — needed by bidirectional tests.
    Echo,
    /// Only tally received bytes. Used by the one-way throughput harness, which never
    /// supplies return-path SURBs (see [`EchoServer::with_counter`]).
    CountOnly,
}

fn cluster_fixture_inner(
    configs: Vec<TestNodeConfig>,
    chain_client: BlokliTestClient<FullStateEmulator>,
    echo_mode: EchoMode,
) -> ClusterGuard {
    let size = configs.len();
    if !(1..=SWARM_N).contains(&size) {
        panic!("{size} must be between 1 and {SWARM_N}");
    }

    // Reduce mixer delay range so tests don't stall on mixing latency.
    // SAFETY: `Once` guarantees this runs only once, before any async context.
    INIT_TEST_ENV.call_once(|| {
        // Safety: `Once` ensures single execution in a context where no
        // tokio runtime has been started yet (cluster_fixture runs before
        // any async block, and build_role_cluster's sub-tasks create their
        // own runtimes after spawning).
        unsafe { std::env::set_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS", "20") };
    });

    // Initialize the global Rayon thread pool for SPHINX crypto operations.
    // Without this, pool_thread_count() returns 0 and all pool-based concurrency
    // limits (output_concurrency, input_concurrency, encode headroom) fall back to
    // avail_parallelism * 8, allowing SURB bursts to flood Rayon and starve data.
    // Using avail_parallelism / 2 so Rayon and Tokio don't compete for every core.
    // Ignores the error: returns Err when the pool is already initialised (serial
    // test runs), which is fine — pool_thread_count() already has the correct value.
    let rayon_threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).max(1))
        .unwrap_or(4);
    let _ = hopr_utils::parallelize::cpu::init_thread_pool(rayon_threads);

    // Use the first SWARM_N onchain keypairs from the chainenv fixture
    let onchain_keys = NODE_CHAIN_KEYS[0..size].to_vec();
    let offchain_keys = NODE_OFFCHAIN_KEYS[0..size].to_vec();
    let safes = NODE_SAFES_MODULES[0..size]
        .iter()
        .map(|(safe, module)| NodeSafeConfig {
            safe_address: *safe,
            module_address: *module,
        })
        .collect::<Vec<_>>();

    // Shared counter: all EchoServer instances across all nodes write to this.
    let echo_received = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Setup nodes
    let cluster: Vec<TestedHopr> = (0..size)
        .map(|i| {
            let onchain_keys = onchain_keys.clone();
            let offchain_keys = offchain_keys.clone();
            let safes = safes.clone();
            let win_prob = configs[i].win_prob;
            let incoming_pix_config = configs[i].incoming_pix_config.clone();
            let idle_timeout_ms = configs[i].idle_timeout_ms;
            let pix_global_config = configs[i].pix_global_config;
            let transit_latency = configs[i].transit_latency;
            let pipeline = configs[i].pipeline;
            let surb_balance_notify_period = configs[i].surb_balance_notify_period;
            let establish_retry_timeout = configs[i].establish_retry_timeout;
            let host = configs[i].host.clone();
            let echo_counter = echo_received.clone();

            let blokli_client = chain_client
                .clone()
                .with_mutator(FullStateEmulator::new(safes[i].module_address));

            std::thread::spawn(move || {
                // This runtime holds all the tasks spawned by the Hopr node.
                // It must live as long as the Hopr node, otherwise the tasks will terminate.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(
                        std::thread::available_parallelism()
                            .map(|v| v.get())
                            .unwrap_or(1)
                            .div(size)
                            .max(3)
                            - 1,
                    )
                    .thread_stack_size(5 * 1024 * 1024)
                    .thread_name(format!("hopr-node-{i}"))
                    .enable_all()
                    .build()
                    .expect("failed to build Tokio runtime");

                let result = runtime.block_on(async {
                    let mut connector = create_trustful_hopr_blokli_connector(
                        &onchain_keys[i],
                        BlockchainConnectorConfig::default(),
                        blokli_client,
                        safes[i].module_address,
                    )
                    .await
                    .expect("failed to create HoprBlockchainSafeConnector for node");

                    connector
                        .connect()
                        .await
                        .expect("failed to connect to HoprBlockchainSafeConnector");

                    let connector = std::sync::Arc::new(connector);

                    let config = create_hopr_instance_config(
                        crate::config::HostConfig {
                            address: host,
                            port: 3001 + i as u16,
                        },
                        safes[i],
                        win_prob,
                        incoming_pix_config,
                        idle_timeout_ms,
                        pix_global_config,
                        transit_latency,
                        pipeline,
                        surb_balance_notify_period,
                        establish_retry_timeout,
                    );

                    let instance = crate::testing::wiring::build_full_with_chain(
                        &onchain_keys[i],
                        &offchain_keys[i],
                        config,
                        Some(hopr_ct_full_network::EgressConfig::default()),
                        connector.clone(),
                        match echo_mode {
                            EchoMode::Echo => EchoServer::with_counter_and_echo(echo_counter),
                            EchoMode::CountOnly => EchoServer::with_counter(echo_counter),
                        },
                    )
                    .await?;

                    anyhow::Ok((instance, connector))
                });

                result.map(|(instance, connector)| TestedHopr::new(runtime, instance, connector))
            })
            .join()
            .map_err(|_| anyhow::anyhow!("hopr node starting thread panicked"))
            .and_then(identity)
            .inspect_err(|error| tracing::error!(%error, "hopr node failed to start"))
        })
        .collect::<Result<Vec<_>, _>>()
        .expect("one or more HOPR nodes could not be created");

    let swarm_size = cluster.len();
    let cluster = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("failed to build Tokio runtime in local thread");

        rt.block_on(async {
            // Wait for all nodes to reach the 'Running' state.
            // Use generous timeouts to accommodate CI and coverage instrumentation overhead.
            futures::future::try_join_all(cluster.iter().map(|instance| {
                wait_for_status(instance, &HoprState::Running).timeout(futures_time::time::Duration::from_secs(360))
            }))
            .await
            .expect("status wait failed");

            // Wait for full mesh connectivity and probe warmup.
            // Connection establishment in the test environment is slow (~100s for 3 nodes)
            // and probe warmup needs additional rounds after connections are up.
            // Use generous timeouts to accommodate CI and coverage instrumentation overhead.
            futures::future::try_join_all(cluster.iter().map(|instance| {
                wait_for_connectivity(instance, swarm_size).timeout(futures_time::time::Duration::from_secs(480))
            }))
            .await
            .expect("connectivity wait failed");
        });
        cluster
    })
    .join()
    .expect("cluster readiness thread panicked");

    info!(swarm_size, "CLUSTER STARTED");

    ClusterGuard {
        cluster,
        chain_client,
        echo_received,
    }
}

/// Intermediate result from a `block_on` build — avoids moving `runtime` into the async block.
enum RawRoleNode {
    Entry(
        Arc<crate::testing::wiring::EdgeHopr<TestingConnector>>,
        TestingConnector,
    ),
    Relay(
        Arc<crate::testing::wiring::FullHopr<TestingConnector>>,
        TestingConnector,
    ),
    Exit(
        Arc<crate::testing::wiring::EdgeHopr<TestingConnector>>,
        TestingConnector,
    ),
}

enum RoleThreadNode {
    Entry(TestedHopr<()>),
    Relay(TestedHopr),
    Exit(TestedHopr<()>),
}

/// A guard for role-typed clusters (Entry + Relays + Exit).
///
/// Unlike `ClusterGuard` which holds a flat `Vec<TestedHopr>` of relays,
/// this guard preserves the node roles so callers can access `entry`,
/// `relays`, and `exit` by name while keeping their distinct `TMgr` types.
pub struct RoleClusterGuard {
    pub entry: TestedHopr<()>,
    pub relays: Vec<TestedHopr>,
    pub exit: TestedHopr<()>,
    pub chain_client: BlokliTestClient<FullStateEmulator>,
}

/// Builds a role-typed cluster with one Entry, N Relays, and one Exit.
///
/// Each node is built with the correct transport role (`run_entry` / `run_relay` / `run_exit`).
/// Entry and Exit nodes use `()` as their ticket manager (no ticket processing).
/// Relay nodes use `SharedTicketManager` (full ticket processing).
///
/// This function is separate from `cluster_fixture` and `ClusterGuard` — those
/// remain unchanged for backward compatibility with existing tests.
pub async fn build_role_cluster(
    entry_cfg: TestNodeConfig,
    relay_cfgs: Vec<TestNodeConfig>,
    exit_cfg: TestNodeConfig,
) -> anyhow::Result<RoleClusterGuard> {
    build_role_cluster_with_exit_server(entry_cfg, relay_cfgs, exit_cfg, EchoServer::new()).await
}

/// [`build_role_cluster`] with the Exit's session server under the caller's control.
///
/// Only the Exit's server is swappable, because the Entry and the relays never receive an incoming
/// Session in these clusters — the Entry opens them and the relays only forward. A test that needs to
/// *hold* the Exit-side `IncomingSession` rather than have it echoed passes
/// [`SessionCaptureServer`](super::dummies::SessionCaptureServer) here, which is what makes the Exit
/// side of a Session closable from the test.
pub async fn build_role_cluster_with_exit_server<Srv>(
    entry_cfg: TestNodeConfig,
    relay_cfgs: Vec<TestNodeConfig>,
    exit_cfg: TestNodeConfig,
    exit_server: Srv,
) -> anyhow::Result<RoleClusterGuard>
where
    Srv: hopr_api::node::HoprSessionServer<Session = hopr_transport::IncomingSession, Error: std::fmt::Display>
        + Clone
        + Send
        + Sync
        + 'static,
{
    build_role_cluster_on_chain(entry_cfg, relay_cfgs, exit_cfg, exit_server, build_blokli_client()).await
}

/// [`build_role_cluster_with_exit_server`] on the stress chain: [`STRESS_INITIAL_SAFE_TOKEN`] per safe and a network
/// minimum winning probability of [`STRESS_WIN_PROB`], so high-volume runs do not exhaust their channels.
pub async fn build_stress_role_cluster_with_exit_server<Srv>(
    entry_cfg: TestNodeConfig,
    relay_cfgs: Vec<TestNodeConfig>,
    exit_cfg: TestNodeConfig,
    exit_server: Srv,
) -> anyhow::Result<RoleClusterGuard>
where
    Srv: hopr_api::node::HoprSessionServer<Session = hopr_transport::IncomingSession, Error: std::fmt::Display>
        + Clone
        + Send
        + Sync
        + 'static,
{
    build_role_cluster_on_chain(
        entry_cfg,
        relay_cfgs,
        exit_cfg,
        exit_server,
        build_stress_blokli_client(),
    )
    .await
}

async fn build_role_cluster_on_chain<Srv>(
    entry_cfg: TestNodeConfig,
    relay_cfgs: Vec<TestNodeConfig>,
    exit_cfg: TestNodeConfig,
    exit_server: Srv,
    chain_client: BlokliTestClient<FullStateEmulator>,
) -> anyhow::Result<RoleClusterGuard>
where
    Srv: hopr_api::node::HoprSessionServer<Session = hopr_transport::IncomingSession, Error: std::fmt::Display>
        + Clone
        + Send
        + Sync
        + 'static,
{
    let total_size = 1 + relay_cfgs.len() + 1;
    if !(3..=SWARM_N).contains(&total_size) {
        anyhow::bail!("total cluster size {total_size} must be between 3 and {SWARM_N}");
    }

    // Reduce mixer delay range so tests don't stall on mixing latency.
    INIT_TEST_ENV.call_once(|| {
        // Safety: `Once` ensures single execution in a context where no
        // tokio runtime has been started yet (build_role_cluster spawns
        // threads with their own runtimes afterwards).
        unsafe { std::env::set_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS", "20") };
    });

    // Assign onchain keys: entry = 0, relays = 1..N, exit = N
    let all_cfgs = {
        let mut cfgs = vec![entry_cfg];
        cfgs.extend(relay_cfgs);
        cfgs.push(exit_cfg);
        cfgs
    };
    let onchain_keys = NODE_CHAIN_KEYS[0..total_size].to_vec();
    let offchain_keys = NODE_OFFCHAIN_KEYS[0..total_size].to_vec();
    let safes = NODE_SAFES_MODULES[0..total_size]
        .iter()
        .map(|(safe, module)| NodeSafeConfig {
            safe_address: *safe,
            module_address: *module,
        })
        .collect::<Vec<_>>();
    // Entry and Exit run non-relaying pipelines that refuse forwarded packets. Keep them out of
    // background loopback intermediates, which would otherwise fail at and poison those hops.
    let non_relaying = std::sync::Arc::new(
        [offchain_keys[0].public(), offchain_keys[total_size - 1].public()]
            .into_iter()
            .copied()
            .collect::<std::collections::HashSet<_>>(),
    );

    let handles: Vec<_> = (0..total_size)
        .map(|i| {
            let onchain_keys = onchain_keys.clone();
            let offchain_keys = offchain_keys.clone();
            let safes = safes.clone();
            let non_relaying = non_relaying.clone();
            let cfg = all_cfgs[i].clone();
            let blokli_client = chain_client
                .clone()
                .with_mutator(FullStateEmulator::new(safes[i].module_address));
            let is_entry = i == 0;
            let is_exit = i == total_size - 1;
            // Cloned per thread rather than moved: only the Exit's branch reads it, but each thread's
            // closure must own something, and the server is `Clone` precisely so a captured session
            // handle can be shared back out to the test.
            let exit_server = exit_server.clone();

            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(
                        std::thread::available_parallelism()
                            .map(|v| v.get())
                            .unwrap_or(1)
                            .div(total_size)
                            .max(3)
                            - 1,
                    )
                    .thread_stack_size(5 * 1024 * 1024)
                    .thread_name(format!("hopr-node-{i}"))
                    .enable_all()
                    .build()
                    .expect("failed to build Tokio runtime");

                let result = runtime.block_on(async {
                    let mut connector = create_trustful_hopr_blokli_connector(
                        &onchain_keys[i],
                        BlockchainConnectorConfig::default(),
                        blokli_client,
                        safes[i].module_address,
                    )
                    .await
                    .expect("failed to create HoprBlockchainSafeConnector for node");

                    connector
                        .connect()
                        .await
                        .expect("failed to connect to HoprBlockchainSafeConnector");

                    let connector = std::sync::Arc::new(connector);

                    let config = create_hopr_instance_config(
                        crate::config::HostConfig {
                            address: cfg.host.clone(),
                            port: 3001 + i as u16,
                        },
                        safes[i],
                        cfg.win_prob,
                        cfg.incoming_pix_config,
                        cfg.idle_timeout_ms,
                        cfg.pix_global_config,
                        cfg.transit_latency,
                        cfg.pipeline,
                        cfg.surb_balance_notify_period,
                        cfg.establish_retry_timeout,
                    );

                    let prober = Some(hopr_ct_full_network::EgressConfig::default());

                    let node: anyhow::Result<RawRoleNode> = if is_entry {
                        let instance = crate::testing::wiring::build_entry_with_chain_excluding_loopback_nodes(
                            &onchain_keys[i],
                            &offchain_keys[i],
                            config,
                            prober,
                            connector.clone(),
                            EchoServer::new(),
                            non_relaying,
                        )
                        .await?;
                        Ok(RawRoleNode::Entry(instance, connector))
                    } else if is_exit {
                        let instance = crate::testing::wiring::build_exit_with_chain_excluding_loopback_nodes(
                            &onchain_keys[i],
                            &offchain_keys[i],
                            config,
                            prober,
                            connector.clone(),
                            exit_server,
                            non_relaying,
                        )
                        .await?;
                        Ok(RawRoleNode::Exit(instance, connector))
                    } else {
                        let instance = crate::testing::wiring::build_full_with_chain_excluding_loopback_nodes(
                            &onchain_keys[i],
                            &offchain_keys[i],
                            config,
                            prober,
                            connector.clone(),
                            EchoServer::new(),
                            non_relaying,
                        )
                        .await?;
                        Ok(RawRoleNode::Relay(instance, connector))
                    };

                    node
                });

                result.map(|raw| match raw {
                    RawRoleNode::Entry(instance, connector) => {
                        RoleThreadNode::Entry(TestedHopr::<()>::new(runtime, instance, connector))
                    }
                    RawRoleNode::Exit(instance, connector) => {
                        RoleThreadNode::Exit(TestedHopr::<()>::new(runtime, instance, connector))
                    }
                    RawRoleNode::Relay(instance, connector) => {
                        RoleThreadNode::Relay(TestedHopr::new(runtime, instance, connector))
                    }
                })
            })
        })
        .collect();

    let mut entry: Option<TestedHopr<()>> = None;
    let mut relays: Vec<TestedHopr> = Vec::new();
    let mut exit: Option<TestedHopr<()>> = None;

    for handle in handles {
        let thread_result = handle
            .join()
            .map_err(|_| anyhow::anyhow!("a hopr node thread panicked"))?
            .map_err(|e| anyhow::anyhow!("hopr node build failed: {e}"))?;

        match thread_result {
            RoleThreadNode::Entry(n) => entry = Some(n),
            RoleThreadNode::Relay(n) => relays.push(n),
            RoleThreadNode::Exit(n) => exit = Some(n),
        }
    }

    let entry = entry.expect("entry should be set");
    let exit = exit.expect("exit should be set");

    // Wait for all nodes to reach Running state
    wait_for_status(&entry, &HoprState::Running).await;
    for relay in &relays {
        wait_for_status(relay, &HoprState::Running).await;
    }
    wait_for_status(&exit, &HoprState::Running).await;

    // Wait for P2P connectivity on all nodes (libp2p connections).
    // Probe warmup is only meaningful for relays — Entry/Exit nodes use
    // `drain_incoming_data` for their socket reader which drops probe
    // echo responses, making probe warmup stall indefinitely.
    wait_for_p2p_connectivity(&entry, total_size).await;
    for relay in &relays {
        wait_for_connectivity(relay, total_size).await;
    }
    wait_for_p2p_connectivity(&exit, total_size).await;

    info!(total_size, "ROLE CLUSTER STARTED");

    Ok(RoleClusterGuard {
        entry,
        relays,
        exit,
        chain_client,
    })
}

/// Waits for P2P connectivity without probe warmup.
///
/// Checks only that `connected_peers` reaches `swarm_size - 1` — suitable for
/// Entry/Exit nodes which do not run a probe-based liveness system.
pub async fn wait_for_p2p_connectivity<TMgr: 'static + Send + Sync>(instance: &TestedHopr<TMgr>, swarm_size: usize) {
    info!("Waiting for full connectivity");
    loop {
        let peers = instance.inner().network_view().connected_peers();

        if peers.len() == swarm_size - 1 {
            break;
        }

        tracing::trace!(
            "{} peers connected on {}, waiting for full mesh",
            peers.len(),
            instance.address()
        );
        sleep(Duration::from_secs(1)).await;
    }
}

pub async fn wait_for_connectivity<TMgr: 'static + Send + Sync>(instance: &TestedHopr<TMgr>, swarm_size: usize) {
    info!("Waiting for full connectivity");
    loop {
        let peers = instance.inner().network_view().connected_peers();

        if peers.len() == swarm_size - 1 {
            break;
        }

        tracing::trace!(
            "{} peers connected on {}, waiting for full mesh",
            peers.len(),
            instance.address()
        );
        sleep(Duration::from_millis(200)).await;
    }

    // Wait for probe warmup: all connected peers should be individually reachable.
    // Since `network_peer_info` was removed, we use `is_connected` as the liveness check.
    info!("Waiting for probe warmup");
    loop {
        let peers = instance.inner().network_view().connected_peers();

        let observed = peers
            .iter()
            .filter(|p| instance.inner().network_view().is_connected(p))
            .count();

        if observed == swarm_size - 1 {
            break;
        }

        tracing::trace!(
            "{observed}/{} peers observed on {}, waiting for probe warmup",
            swarm_size - 1,
            instance.address()
        );
        sleep(Duration::from_millis(200)).await;
    }
}

pub async fn wait_for_status<TMgr: 'static + Send + Sync>(instance: &TestedHopr<TMgr>, expected_status: &HoprState) {
    info!(
        "Waiting for node {} to reach status {:?}",
        instance.address(),
        expected_status
    );
    loop {
        let status = HoprNodeOperations::status(instance.inner());
        if &status == expected_status {
            break;
        }

        tracing::trace!("{status} on {}, waiting for {expected_status}", instance.address());
        sleep(Duration::from_millis(200)).await;
    }
}

// ── PIX cluster helpers ──────────────────────────────────────────────────────

/// Funding for each channel [`open_path_channels`] opens on the default chain.
const PIX_CLUSTER_CHANNEL_FUNDING: &str = "15000 wxHOPR";

/// Funding for each channel on the stress chain, enough for ~100k packets per direction.
const PIX_STRESS_CHANNEL_FUNDING: &str = "1000000 wxHOPR";

/// Which chain a PIX cluster runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixClusterChain {
    /// The default test chain: small safes, 100% winning probability.
    Default,
    /// The stress chain ([`STRESS_INITIAL_SAFE_TOKEN`], [`STRESS_WIN_PROB`]) for volumes that would drain a default
    /// channel.
    Stress,
}

/// Builds an Entry → N relays → Exit cluster with the Exit's PIX config and the Entry's global PIX
/// dimensions, opens bidirectional channels along the path and waits for the graph.
///
/// `idle_timeout` applies to both ends and `entry_establish_retry_timeout` overrides the Entry's
/// Session establishment retry delay when set.
pub async fn build_pix_cluster_with_global_config<Srv>(
    hops: usize,
    exit_pix: crate::exports::transport::session::IncomingSessionPixConfig,
    idle_timeout: Duration,
    entry_pix_global_config: crate::exports::transport::config::PixGlobalConfig,
    exit_server: Srv,
    entry_establish_retry_timeout: Option<Duration>,
    chain: PixClusterChain,
) -> anyhow::Result<RoleClusterGuard>
where
    Srv: hopr_api::node::HoprSessionServer<Session = hopr_transport::IncomingSession, Error: std::fmt::Display>
        + Clone
        + Send
        + Sync
        + 'static,
{
    let (win_prob, relay_prob) = match chain {
        PixClusterChain::Default => (1.0, MINIMUM_INCOMING_WIN_PROB),
        PixClusterChain::Stress => (STRESS_WIN_PROB, STRESS_WIN_PROB),
    };
    let entry_cfg = TestNodeConfig {
        win_prob,
        pix_global_config: Some(entry_pix_global_config),
        idle_timeout_ms: idle_timeout.as_millis() as u64,
        establish_retry_timeout: entry_establish_retry_timeout,
        ..Default::default()
    };
    let relay_cfgs = vec![TestNodeConfig::with_probability(relay_prob); hops];
    let exit_cfg = TestNodeConfig {
        win_prob,
        incoming_pix_config: Some(exit_pix),
        idle_timeout_ms: idle_timeout.as_millis() as u64,
        ..Default::default()
    };
    let (cluster, funding) = match chain {
        PixClusterChain::Default => (
            build_role_cluster_with_exit_server(entry_cfg, relay_cfgs, exit_cfg, exit_server).await?,
            PIX_CLUSTER_CHANNEL_FUNDING,
        ),
        PixClusterChain::Stress => (
            build_stress_role_cluster_with_exit_server(entry_cfg, relay_cfgs, exit_cfg, exit_server).await?,
            PIX_STRESS_CHANNEL_FUNDING,
        ),
    };

    open_path_channels_funded(&cluster, hops, funding).await?;
    Ok(cluster)
}

/// Opens bidirectional channels along Entry → relays → Exit and waits for the graph.
pub async fn open_path_channels(cluster: &RoleClusterGuard, hops: usize) -> anyhow::Result<()> {
    open_path_channels_funded(cluster, hops, PIX_CLUSTER_CHANNEL_FUNDING).await
}

/// As [`open_path_channels`], funding every channel with `funding` (a `HoprBalance` string).
pub async fn open_path_channels_funded(cluster: &RoleClusterGuard, hops: usize, funding: &str) -> anyhow::Result<()> {
    // `hops.saturating_sub(1)` below shows the zero case was considered, but the two `relays`
    // indices around it are unguarded and `hops - 1` underflows before either can fail. No caller
    // passes zero today; this is a shared helper taking `hops` as a parameter, so say so rather
    // than leaving the next one an arithmetic panic.
    if hops == 0 {
        anyhow::bail!("open_path_channels needs at least one relay; a zero-hop path has no channels to open");
    }

    tracing::info!("opening channels");
    let funding = funding.parse::<HoprBalance>()?;

    macro_rules! open_chan {
        ($from:expr, $to:expr) => {{
            IncentiveChannelOperations::open_channel(&*$from.instance, $to.instance.identity().node_address, funding)
                .await
                .context("opening channel must succeed")?;
        }};
    }

    // Forward: Entry → Relay[0] → ... → Exit
    open_chan!(cluster.entry, cluster.relays[0]);
    for i in 0..hops.saturating_sub(1) {
        open_chan!(cluster.relays[i], cluster.relays[i + 1]);
    }
    open_chan!(cluster.relays[hops - 1], cluster.exit);

    // Backward: Exit → Relay[N-1] → ... → Entry
    open_chan!(cluster.exit, cluster.relays[hops - 1]);
    for i in (1..hops).rev() {
        open_chan!(cluster.relays[i], cluster.relays[i - 1]);
    }
    open_chan!(cluster.relays[0], cluster.entry);

    let chain_info = cluster.chain_client.query_chain_info().await?;
    tracing::info!("waiting for channel graph");
    tokio::time::sleep(chain_propagation_delay(&chain_info) * 6).await;
    tracing::info!("channel graph ready");
    Ok(())
}

/// Opens a PIX Session with the caller choosing how many SURBs each data packet may carry
/// (`HoprSessionClientConfig::max_surbs_per_data_packet`).
///
/// `1` follows the Entry's SURB balancer; `usize::MAX` fills every packet with SURBs regardless, the
/// shape that reproduces an Entry out-producing its Exit.
pub async fn establish_pix_session_with_surbs(
    cluster: &RoleClusterGuard,
    hops: usize,
    surb_management: Option<crate::SurbBalancerConfig>,
    rate_control: bool,
    max_surbs_per_data_packet: usize,
) -> anyhow::Result<crate::HoprSession> {
    let capabilities = if rate_control {
        SessionCapability::Segmentation | SessionCapability::UsePIX
    } else {
        SessionCapability::Segmentation | SessionCapability::NoRateControl | SessionCapability::UsePIX
    };
    establish_pix_session_with_capabilities(
        cluster,
        hops,
        surb_management,
        capabilities,
        max_surbs_per_data_packet,
        None,
    )
    .await
}

/// As [`establish_pix_session_with_surbs`], with the Session's capabilities under the caller's control.
///
/// `UsePIX` must be among them. A test that needs a lossless stream adds `RetransmissionAck`.
pub async fn establish_pix_session_with_capabilities(
    cluster: &RoleClusterGuard,
    hops: usize,
    surb_management: Option<crate::SurbBalancerConfig>,
    capabilities: SessionCapabilities,
    max_surbs_per_data_packet: usize,
    flow_control: Option<crate::FlowControlConfig>,
) -> anyhow::Result<crate::HoprSession> {
    let routing = hops.try_into()?;
    let ip = IpOrHost::from_str(":0")?;
    let (session, _) = tokio::time::timeout(
        Duration::from_secs(120),
        cluster.entry.inner().connect_to(
            cluster.exit.address(),
            SessionTarget::UdpStream(SealedHost::Plain(ip)),
            HoprSessionClientConfig {
                forward_path: routing,
                return_path: routing,
                capabilities,
                pseudonym: None,
                pix_pool: Default::default(),
                surb_management,
                max_surbs_per_data_packet,
                flow_control,
                max_frame_age: None,
                max_frames_behind_gap: None,
            },
        ),
    )
    .await
    .context("session connection timed out after 120s")??;
    Ok(session)
}

/// A PIX lifecycle milestone the fill tests wait on, with when it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixMilestone {
    /// The supervisor asked for the deposit data of a cycle.
    Requested(hopr_api::node::PixAddressId),
    /// A deposit was asked for and signalled.
    Funded(hopr_api::node::PixAddressId),
    /// A cycle recovered its private key — the thing fill exists to make happen.
    Recovered(hopr_api::node::PixAddressId),
}

/// Drives the Exit's PIX event stream in the background, reporting milestones as they land.
///
/// Started *before* the Session is established, and that ordering is load-bearing rather than tidy:
/// the Exit blocks its first `SsaRequest` on the deposit pool with a three-second budget, while
/// `connect_to` on a Session with a SURB balancer does not return until the balancer has filled —
/// comfortably longer than that. A test that only begins answering once it holds the Session has
/// already lost the first cycle to a deposit-data timeout, which the Entry is told as `Busy`, and would report that as
/// a fill failure.
///
/// Every deposit is signalled and every deposit-data request is answered with empty data, which is
/// what the deposit pool this cluster does not have would do. The tests then only have to say which
/// milestones they are waiting for.
pub fn spawn_exit_pix_driver(
    cluster: &RoleClusterGuard,
) -> (
    tokio::task::JoinHandle<()>,
    futures::channel::mpsc::UnboundedReceiver<(PixMilestone, std::time::Instant)>,
) {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    (
        drive_exit_pix(cluster, |_| (), move |m, at, ()| tx.unbounded_send((m, at)).is_ok()),
        rx,
    )
}

/// As [`spawn_exit_pix_driver`], carrying `probe`'s reading with each milestone.
///
/// `probe` runs as the event arrives, before it waits in the channel. For `Funded` that is before the deposit is
/// signalled, so the reading holds nothing the deposit set off.
pub fn spawn_exit_pix_driver_with_probe<T: Send + 'static>(
    cluster: &RoleClusterGuard,
    probe: impl FnMut(&PixMilestone) -> T + Send + 'static,
) -> (
    tokio::task::JoinHandle<()>,
    futures::channel::mpsc::UnboundedReceiver<(PixMilestone, std::time::Instant, T)>,
) {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let emit = move |m, at, reading| tx.unbounded_send((m, at, reading)).is_ok();
    (drive_exit_pix(cluster, probe, emit), rx)
}

/// The driver loop shared by both spawners; `emit` reports a milestone with `probe`'s reading and returns whether
/// anyone still listens.
fn drive_exit_pix<T: Send + 'static>(
    cluster: &RoleClusterGuard,
    mut probe: impl FnMut(&PixMilestone) -> T + Send + 'static,
    mut emit: impl FnMut(PixMilestone, std::time::Instant, T) -> bool + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let mut events = Box::pin(cluster.exit.inner().subscribe_pix_events());
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            match event {
                PixEvent::DepositAddressReceived(data) => {
                    tracing::info!(id = ?data.id, "Exit: DepositAddressReceived");
                    let funded = PixMilestone::Funded(data.id);
                    let reading = probe(&funded);
                    let mut notifier = data.deposit_updated;
                    if notifier.send((data.id, HoprBalance::new_base(1))).await.is_err() {
                        tracing::warn!(id = ?data.id, "the deposit notifier is gone");
                        break;
                    }
                    if !emit(funded, std::time::Instant::now(), reading) {
                        break;
                    }
                }
                PixEvent::PrivateKeyRecovered(data) => {
                    tracing::info!(id = ?data.id, "Exit: PrivateKeyRecovered");
                    let recovered = PixMilestone::Recovered(data.id);
                    let reading = probe(&recovered);
                    if !emit(recovered, std::time::Instant::now(), reading) {
                        break;
                    }
                }
                PixEvent::DepositDataRequest(request) => {
                    let pool = request.pool;
                    let mut created = request.deposit_data_created;
                    for id in request.deposit_ids {
                        let requested = PixMilestone::Requested(id);
                        let reading = probe(&requested);
                        let _ = emit(requested, std::time::Instant::now(), reading);
                        if created
                            .send(PixDepositData::new(pool, id, Box::<[u8]>::default()))
                            .await
                            .is_err()
                        {
                            tracing::warn!("the deposit-data channel is gone");
                            break;
                        }
                    }
                }
                other => tracing::debug!("Exit PixEvent: {other:?}"),
            }
        }
        tracing::info!("exit PIX driver exited");
    })
}
