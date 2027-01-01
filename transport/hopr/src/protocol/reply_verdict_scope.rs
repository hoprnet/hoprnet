//! Reply verdicts from one Exit's withheld replies stay scoped to that Exit, its return draws and its
//! sessions. The scenario tests are driven through the codec's own hooks (`on_minted`, `on_replied`)
//! and the flush (`refresh_relayer_health`), in real time, with nothing backdated; the two trailing
//! tests drive `RelayerHealth` directly and backdate races and verdicts.

use anyhow::Context;
use hopr_api::{
    graph::{EdgeObservableRead, NetworkGraphWrite},
    types::{
        crypto::{
            crypto_traits::Randomizable,
            prelude::{ChainKeypair, Keypair, OffchainKeypair},
        },
        primitive::primitives::Address,
    },
};
use hopr_network_graph::petgraph::ChannelGraph;

use super::*;

fn address() -> Address {
    ChainKeypair::random().public().to_address()
}

fn id(n: u32) -> HoprSurbId {
    let mut id = [0u8; SURB_ID_SIZE];
    id[..4].copy_from_slice(&n.to_be_bytes());
    id
}

struct OpenChannels(Vec<(OffchainPublicKey, Address)>);

#[async_trait::async_trait]
impl PathAddressResolver for OpenChannels {
    async fn resolve_transport_address(
        &self,
        address: &Address,
    ) -> Result<Option<OffchainPublicKey>, hopr_api::types::internal::errors::PathError> {
        Ok(self.0.iter().find(|(_, a)| a == address).map(|(k, _)| *k))
    }

    async fn resolve_chain_address(
        &self,
        key: &OffchainPublicKey,
    ) -> Result<Option<Address>, hopr_api::types::internal::errors::PathError> {
        Ok(self.0.iter().find(|(k, _)| k == key).map(|(_, a)| *a))
    }

    async fn get_channel(
        &self,
        src: &Address,
        dst: &Address,
    ) -> Result<Option<ChannelEntry>, hopr_api::types::internal::errors::PathError> {
        Ok(ChannelEntry::builder()
            .between(*src, *dst)
            .amount(100)
            .ticket_index(1)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()
            .ok())
    }
}

struct World {
    codec: SurbTelemetryCodec<()>,
    graph: ChannelGraph,
    resolver: OpenChannels,
    me: OffchainPublicKey,
    next: u32,
}

impl World {
    /// Mints the SURB pair of one packet of `session` to `exit`: the first SURB returns over `first`, the
    /// second over `second` (one-hop return paths). Returns the two SURB ids.
    async fn mint(
        &mut self,
        session: HoprPseudonym,
        exit: OffchainPublicKey,
        first: OffchainPublicKey,
        second: OffchainPublicKey,
    ) -> anyhow::Result<(HoprSurbId, HoprSurbId)> {
        let mut return_paths = Vec::new();
        for relayer in [first, second] {
            return_paths.push(
                ValidatedPath::new(
                    exit,
                    TransportPath::new([relayer, self.me]).context("a return path of two hops")?,
                    &self.resolver,
                )
                .await
                .context("a return path through the relayer")?,
            );
        }
        let ids = (id(self.next), id(self.next + 1));
        self.next += 2;
        self.codec.on_minted(
            &ResolvedTransportRouting::Forward {
                pseudonym: session,
                forward_path: ValidatedPath::direct(exit, address()),
                return_paths,
            },
            &[ids.0, ids.1],
        );
        Ok(ids)
    }

    fn reply(&self, surb: &HoprSurbId) {
        self.codec.on_replied(surb);
    }

    async fn flush(&self) -> Vec<HoprPseudonym> {
        refresh_relayer_health(&self.codec.registry, &self.graph, 4, 1.0, || async {}).await
    }

    fn edge_health(&self, from: &OffchainPublicKey, to: &OffchainPublicKey) -> Option<f64> {
        self.graph.edge(from, to).and_then(|edge| edge.health())
    }
}

struct Outcome {
    /// Sessions handed back for a SURB generation advance by the flush that confirmed the verdict.
    advanced: Vec<&'static str>,
    /// Health on the Entry's own forward edge into A, and on the other Exit's return edge into A.
    forward_edge_into_a: Option<f64>,
    other_exits_edge_into_a: Option<f64>,
    /// SURBs of the other Exit's session still pending (its stock as the Entry counts it), of 6 minted.
    other_sessions_pending: usize,
    /// Relayers judged dead at once at the end.
    dead_at_once: usize,
    /// Whether A is judged dead for Exit X, and excluded from X's or Y's return draws.
    judged_for_x: bool,
    excluded_for_x: bool,
    excluded_for_y: bool,
}

/// The Entry has a session with Exit X and an idle one with Exit Y, both over one-hop return paths.
/// With `withhold`, X never spends a SURB whose first relayer is the one it wants judged; without, it
/// spends every pair oldest first, as the released Exit does.
async fn scenario(withhold: bool) -> anyhow::Result<Outcome> {
    let me = *OffchainKeypair::random().public();
    let graph = ChannelGraph::new(me);
    let [x, y, a, b, c, d] = [(); 6].map(|_| {
        let key = *OffchainKeypair::random().public();
        graph.add_node(key);
        key
    });
    // The edges the planner walks into A: the Entry's own forward edge, and the return edges from each Exit.
    graph.add_edge(&me, &a)?;
    graph.add_edge(&x, &a)?;
    graph.add_edge(&y, &a)?;
    let resolver = OpenChannels([me, x, y, a, b, c, d].into_iter().map(|key| (key, address())).collect());
    let mut world = World {
        codec: SurbTelemetryCodec::new((), me, path_slots_of(graph.clone()), SurbRoundTripRegistry::default()),
        graph,
        resolver,
        me,
        next: 1,
    };
    let health = world.codec.registry.relayer_health();
    let (with_x, with_y) = (HoprPseudonym::random(), HoprPseudonym::random());

    // The honest Exit Y holds a small stock: three pairs, one SURB of each through A. Its session is idle.
    for _ in 0..3 {
        world.mint(with_y, y, a, b).await?;
    }

    // Step 1: X gives some relayer a measured margin, by spending the second SURB of three pairs 20 ms
    // before the first. Only X decides this order.
    for _ in 0..MIN_RACES {
        let (first, second) = world.mint(with_x, x, b, c).await?;
        world.reply(&second);
        std::thread::sleep(Duration::from_millis(20));
        world.reply(&first);
    }
    health.refresh(4);
    let bar = health
        .relayers
        .iter()
        .filter_map(|entry| entry.usual_margin())
        .max_by(f64::total_cmp)
        .context("three settled races give a bar")?;

    // Step 2: three packets whose first SURB returns over A. X spends the second of each, and the first
    // only if it is honest.
    for _ in 0..MIN_RACES {
        let (first, second) = world.mint(with_x, x, a, c).await?;
        if withhold {
            world.reply(&second);
        } else {
            world.reply(&first);
            world.reply(&second);
        }
    }
    std::thread::sleep(Duration::from_secs_f64(bar) + Duration::from_millis(60));
    // Any later reply, over C alone: "the network is delivering".
    let (over_c, _) = world.mint(with_x, x, c, b).await?;
    world.reply(&over_c);

    assert!(
        world.flush().await.is_empty(),
        "no session is handed back in the flush of the verdict"
    );
    // The next flush, one `surb_flush_interval` (1 s) later.
    std::thread::sleep(Duration::from_secs(1));
    let second_flush = world.flush().await;
    let name = |session: &HoprPseudonym| {
        if *session == with_x {
            "session with X"
        } else if *session == with_y {
            "session with Y"
        } else {
            "unknown"
        }
    };
    let advanced: Vec<&'static str> = second_flush.iter().map(name).collect();
    let forward_edge_into_a = world.edge_health(&me, &a);
    let other_exits_edge_into_a = world.edge_health(&y, &a);
    let mut other_sessions_pending = 0;
    world.codec.registry.pending.for_each(|_, pending| {
        if pending.pseudonym == with_y {
            other_sessions_pending += 1;
        }
    });

    // Step 3: the same again for two more relayers at once, D (never measured) and B (measured).
    for target in [d, b] {
        for _ in 0..MIN_RACES {
            let (first, second) = world.mint(with_x, x, target, c).await?;
            if withhold {
                world.reply(&second);
            } else {
                world.reply(&first);
                world.reply(&second);
            }
        }
    }
    let bar = health
        .relayers
        .iter()
        .filter_map(|entry| entry.usual_margin())
        .max_by(f64::total_cmp)
        .context("a bar")?;
    std::thread::sleep(Duration::from_secs_f64(bar) + Duration::from_millis(60));
    let (over_c, _) = world.mint(with_x, x, c, c).await?;
    world.reply(&over_c);
    world.flush().await;
    let dead_at_once = health.dead.len();

    let judged_for_x = health.reply_verdicts.contains_key(&(exit_tag(&x), a));
    let excluded_for_x = health.excluded_return_relayers(&x).contains(&a);
    let excluded_for_y = health.excluded_return_relayers(&y).contains(&a);

    Ok(Outcome {
        advanced,
        forward_edge_into_a,
        other_exits_edge_into_a,
        other_sessions_pending,
        dead_at_once,
        judged_for_x,
        excluded_for_x,
        excluded_for_y,
    })
}

/// Control: an Exit that spends every pair oldest first gets nobody judged, with the same steps.
#[tokio::test]
async fn control_an_exit_that_spends_oldest_first_gets_no_relayer_judged() -> anyhow::Result<()> {
    let outcome = scenario(false).await?;
    assert!(outcome.advanced.is_empty(), "no session is advanced");
    assert_eq!(None, outcome.forward_edge_into_a);
    assert_eq!(None, outcome.other_exits_edge_into_a);
    assert_eq!(6, outcome.other_sessions_pending);
    assert_eq!(0, outcome.dead_at_once);
    assert!(!outcome.judged_for_x);
    assert!(!outcome.excluded_for_x && !outcome.excluded_for_y);
    Ok(())
}

/// What should hold: what one Exit's withheld replies say stays with that Exit, as the forward-receipt
/// verdict does (#8702, #8710: that Exit only, at most 2 at a time, never wipes SURBs).
#[tokio::test]
async fn withheld_replies_of_one_exit_should_not_reach_other_sessions_or_forward_paths() -> anyhow::Result<()> {
    let outcome = scenario(true).await?;
    let mut wrong = Vec::new();
    if outcome.advanced.contains(&"session with Y") {
        wrong.push(
            "the session with the honest Exit Y is handed back for a SURB generation advance (Y drops its whole stock)",
        );
    }
    if outcome.other_sessions_pending < 6 {
        wrong.push("the stock of the session with Y is written off");
    }
    if outcome.forward_edge_into_a == Some(0.0) {
        wrong.push("the Entry's own forward edge into A is pruned, for every destination");
    }
    if outcome.other_exits_edge_into_a == Some(0.0) {
        wrong.push("the return edge Y->A is pruned");
    }
    if outcome.dead_at_once > 2 {
        wrong.push("more than 2 relayers are judged dead at once on one Exit's replies");
    }
    if !outcome.judged_for_x || !outcome.excluded_for_x {
        wrong.push("the relayer was not judged dead for the Exit whose replies were withheld");
    }
    if outcome.excluded_for_y {
        wrong.push("the relayer is excluded from another Exit's return draws");
    }
    assert!(wrong.is_empty(), "one Exit's withheld replies did this: {wrong:#?}");
    Ok(())
}

const ROUND_TRIP: Duration = Duration::from_millis(200);

fn leg(relayers: &[OffchainPublicKey]) -> ReturnRelayers {
    let mut leg = [None; PATH_ID_SLOTS];
    for (slot, relayer) in leg.iter_mut().zip(relayers) {
        *slot = Some(*relayer);
    }
    leg
}

/// A relayer with `MIN_RACES` overdue replies from `exit`, the network delivering through `healthy`.
fn overdue_replies_from(
    health: &RelayerHealth,
    exit: OffchainPublicKey,
    relayer: OffchainPublicKey,
    healthy: OffchainPublicKey,
) -> anyhow::Result<()> {
    for _ in 0..MIN_RACES {
        health.record(
            healthy,
            Race {
                at: Instant::now() - Duration::from_secs(10),
                margin: 0.05,
                winning_round_trip: ROUND_TRIP.as_secs_f64(),
            },
        );
    }
    for seed in 1..=MIN_RACES as u8 {
        health.open_race_to(
            exit_tag(&exit),
            &leg(&[relayer]),
            id(seed.into()),
            &leg(&[healthy]),
            ROUND_TRIP,
        );
    }
    if let Some(mut history) = health.relayers.get_mut(&relayer) {
        history.open.values_mut().for_each(|race| {
            race.at = Instant::now() - Duration::from_secs(5);
        });
    }
    health.record_reply();
    Ok(())
}

#[test]
fn a_reply_verdict_should_expire_after_its_ttl_and_drop_its_evidence() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, relayer, healthy] = [(); 3].map(|_| *OffchainKeypair::random().public());
    overdue_replies_from(&health, exit, relayer, healthy)?;

    assert!(
        !health.refresh(4).is_empty(),
        "the withheld replies judge the relayer for the Exit"
    );
    let key = (exit_tag(&exit), relayer);
    assert!(health.reply_verdicts.contains_key(&key));
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit));

    health.reply_verdicts.get_mut(&key).context("verdict")?.since =
        Instant::now() - REPLY_VERDICT_TTL - Duration::from_secs(1);
    health.refresh(4);
    assert!(!health.reply_verdicts.contains_key(&key));
    assert!(!health.is_known_dead(&relayer));
    assert!(health.excluded_return_relayers(&exit).is_empty());
    // The overdue replies the verdict was made on are dropped with it, so the next flush does not
    // judge it again at once.
    health.refresh(4);
    assert!(!health.reply_verdicts.contains_key(&key));
    assert!(!health.is_known_dead(&relayer));
    Ok(())
}

#[test]
fn a_fresh_reply_through_the_relayer_should_lift_a_reply_verdict_from_an_independent_exit() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, relayer, healthy] = [(); 3].map(|_| *OffchainKeypair::random().public());
    overdue_replies_from(&health, exit, relayer, healthy)?;
    assert!(!health.refresh(4).is_empty());
    let key = (exit_tag(&exit), relayer);
    assert!(health.reply_verdicts.contains_key(&key));

    // A reply on a SURB minted after the verdict, elsewhere on the relayer's return path, is evidence
    // the relayer delivers, whatever Exit the SURB belongs to.
    health.revive_by_reply(&leg(&[relayer]), Instant::now());
    assert!(!health.reply_verdicts.contains_key(&key));
    assert!(!health.is_known_dead(&relayer));
    assert!(health.excluded_return_relayers(&exit).is_empty());
    Ok(())
}
