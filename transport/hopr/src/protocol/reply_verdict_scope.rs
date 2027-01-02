//! Reply verdicts from one Exit's withheld replies stay scoped to that Exit, its return draws and its
//! sessions. The scenario tests are driven through the codec's own hooks (`on_minted`, `on_replied`)
//! and the flush (`refresh_relayer_health`), in real time, with nothing backdated; the later tests
//! drive `RelayerHealth` directly and backdate races and verdicts.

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

/// `MIN_RACES` overdue replies of `exit` on the two-hop leg `first -> behind`, the network delivering
/// through `healthy`.
fn overdue_over_two_hops(
    health: &RelayerHealth,
    exit: OffchainPublicKey,
    first: OffchainPublicKey,
    behind: OffchainPublicKey,
    healthy: OffchainPublicKey,
) -> anyhow::Result<()> {
    for _ in 0..MIN_RACES {
        health.record(
            healthy,
            Race {
                at: ago(Duration::from_secs(10))?,
                margin: 0.05,
                winning_round_trip: ROUND_TRIP.as_secs_f64(),
            },
        );
    }
    for seed in 1..=MIN_RACES as u8 {
        health.open_race_to(
            exit_tag(&exit),
            &leg(&[first, behind]),
            id(seed.into()),
            &leg(&[healthy]),
            ROUND_TRIP,
        );
    }
    let at = ago(Duration::from_secs(5))?;
    for relayer in [first, behind] {
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history.open.values_mut().for_each(|race| race.at = at);
        }
    }
    health.record_reply();
    Ok(())
}

/// Flush 1 judges `first`, flush 2 confirms it, and `behind` is never judged.
fn judge_and_confirm_first(
    health: &RelayerHealth,
    exit: &OffchainPublicKey,
    first: OffchainPublicKey,
    behind: OffchainPublicKey,
) -> anyhow::Result<((u32, OffchainPublicKey), u32)> {
    let tag = exit_tag(exit);
    let first_key = (tag, first);
    let behind_key = (tag, behind);
    health.refresh(4);
    assert!(
        health.reply_verdicts.contains_key(&first_key),
        "the first hop is judged"
    );
    assert!(
        !health.reply_verdicts.contains_key(&behind_key),
        "the relayer behind it is explained by it"
    );
    health.reply_verdicts.get_mut(&first_key).context("verdict")?.since =
        ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&first_key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );
    assert!(!health.reply_verdicts.contains_key(&behind_key));
    Ok((first_key, tag))
}

fn ago(by: Duration) -> anyhow::Result<Instant> {
    Instant::now().checked_sub(by).context("monotonic clock too young")
}

fn pending_at(session: HoprPseudonym, tag: u32, relayer: OffchainPublicKey, minted_at: Instant) -> PendingSurb {
    PendingSurb {
        exit_tag: tag,
        paths: ForwardAndReturnPath {
            forward: [0; PATH_ID_SLOTS],
            reply: [0; PATH_ID_SLOTS],
        },
        pseudonym: session,
        return_relayers: leg(&[relayer]),
        minted_at,
        partner: None,
        pair_index: 0,
        partner_replied: None,
    }
}

#[test]
fn a_reply_verdict_should_lapse_into_scoped_probation_after_its_ttl() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, other_exit, relayer, healthy] = [(); 4].map(|_| *OffchainKeypair::random().public());
    overdue_replies_from(&health, exit, relayer, healthy)?;

    health.refresh(4);
    let key = (exit_tag(&exit), relayer);
    assert!(health.reply_verdicts.contains_key(&key));
    health.reply_verdicts.get_mut(&key).context("verdict")?.since =
        ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit));
    assert!(health.probation_return_relayers(&exit).is_empty());

    health.reply_verdicts.get_mut(&key).context("verdict")?.since = ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.lapsed && verdict.confirmed),
        "the verdict lapses rather than being dropped"
    );
    assert!(health.is_known_dead(&relayer));
    assert!(
        health.is_scoped_dead_only(&relayer),
        "probation health is not published node-wide"
    );
    assert_eq!(None, health.published.get(&relayer).map(|health| *health));
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit));
    assert_eq!(vec![relayer], health.probation_return_relayers(&exit));
    assert_eq!(
        0,
        health.relayers.get(&relayer).map_or(0, |history| history.open.len()),
        "overdue evidence is dropped with the lapse"
    );
    // The next flush does not judge it again at once.
    health.refresh(4);
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.lapsed));

    // A SURB for another Exit is no probe; one for this Exit puts the relayer back to dead for PROBE_WAIT.
    health.note_minted_scoped(exit_tag(&other_exit), &leg(&[relayer]));
    health.refresh(4);
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.lapsed));
    health.note_minted_scoped(exit_tag(&exit), &leg(&[relayer]));
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed && verdict.probe_wait.is_some())
    );
    assert!(health.is_scoped_dead_only(&relayer), "after probe still scoped");
    assert!(health.probation_return_relayers(&exit).is_empty());
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit));

    // Even past REPLY_VERDICT_TTL, an active wait stays dead until PROBE_WAIT is over.
    health.reply_verdicts.get_mut(&key).context("verdict")?.since = ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    health.refresh(4);
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| !verdict.lapsed));
    health.reply_verdicts.get_mut(&key).context("verdict")?.probe_wait = Some(ago(Duration::from_secs(1))?);
    health.refresh(4);
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.lapsed));
    Ok(())
}

#[tokio::test]
async fn a_lapsed_reply_verdict_should_not_publish_node_wide_health_and_stays_scoped() -> anyhow::Result<()> {
    let me = *OffchainKeypair::random().public();
    let [exit, other_exit, relayer, healthy] = [(); 4].map(|_| *OffchainKeypair::random().public());
    let graph = ChannelGraph::new(me);
    for node in [exit, other_exit, relayer] {
        graph.add_node(node);
    }
    graph.add_edge(&me, &relayer)?;
    graph.add_edge(&exit, &relayer)?;
    graph.add_edge(&other_exit, &relayer)?;
    let registry = SurbRoundTripRegistry::default();
    let health = registry.relayer_health();
    overdue_replies_from(&health, exit, relayer, healthy)?;

    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    let key = (exit_tag(&exit), relayer);
    health.reply_verdicts.get_mut(&key).context("verdict")?.since =
        ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    assert_eq!(
        None,
        graph.edge(&me, &relayer).and_then(|edge| edge.health()),
        "an active per-Exit verdict does not publish health node-wide"
    );

    health.reply_verdicts.get_mut(&key).context("verdict")?.since = ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.lapsed));
    assert!(health.probation_return_relayers(&exit).contains(&relayer));
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit));
    assert_eq!(
        None,
        graph.edge(&me, &relayer).and_then(|edge| edge.health()),
        "a lapsed per-Exit verdict does not publish health node-wide"
    );
    assert_eq!(
        None,
        graph.edge(&other_exit, &relayer).and_then(|edge| edge.health()),
        "another Exit's edge into the relayer is untouched"
    );

    // A probe puts the relayer back to active dead for this Exit only, still hidden node-wide.
    health.note_minted_scoped(exit_tag(&exit), &leg(&[relayer]));
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| !verdict.lapsed));
    assert_eq!(None, graph.edge(&me, &relayer).and_then(|edge| edge.health()));
    assert_eq!(None, graph.edge(&other_exit, &relayer).and_then(|edge| edge.health()));

    // A fresh reply lifts the verdict and restores health.
    health.revive_by_reply(&leg(&[relayer]), Instant::now());
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    let after = graph.edge(&me, &relayer).and_then(|edge| edge.health());
    assert!(
        after.is_none_or(|health| health > 0.5),
        "health restored after revival: {after:?}"
    );
    Ok(())
}

/// A lapsed verdict keeps the session's bump mark across a gap longer than `REBUMP_COOLDOWN`, so
/// reaching the verdict again does not advance the session a second time for the same death.
#[test]
fn a_lapsed_verdict_keeps_the_session_bumped_until_a_reply_revives_the_relayer() -> anyhow::Result<()> {
    let registry = SurbRoundTripRegistry::default();
    let health = registry.relayer_health();
    let [exit, relayer, healthy] = [(); 3].map(|_| *OffchainKeypair::random().public());
    let tag = exit_tag(&exit);
    let session = HoprPseudonym::random();
    let key = (tag, relayer);

    registry
        .pending
        .insert(id(1), pending_at(session, tag, relayer, Instant::now()));
    overdue_replies_from(&health, exit, relayer, healthy)?;
    health.refresh(4);
    health.reply_verdicts.get_mut(&key).context("verdict")?.since =
        ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
    health.refresh(4);
    assert_eq!(
        vec![session],
        registry.write_off_dead(),
        "the confirmed verdict bumps the session"
    );
    assert!(registry.bumped.contains_key(&(session, relayer, tag)));

    // TTL expiry lapses the verdict: it stays scoped to the Exit instead of returning to full health.
    health.reply_verdicts.get_mut(&key).context("verdict")?.since = ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    health.refresh(4);
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.lapsed));
    assert!(health.is_scoped_dead_only(&relayer));
    assert_eq!(None, health.published.get(&relayer).map(|health| *health));

    // A gap longer than REBUMP_COOLDOWN must not age the mark out while the verdict stands.
    let old = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
    registry
        .bumped
        .iter_mut()
        .for_each(|mut entry| *entry.value_mut() = old);
    registry.age_write_offs();
    assert!(
        registry.bumped.contains_key(&(session, relayer, tag)),
        "the bump mark is kept while the relayer is known dead"
    );

    // Re-judged on fresh withheld replies: leftover stock from before the death is not bumped again.
    registry
        .pending
        .insert(id(2), pending_at(session, tag, relayer, ago(Duration::from_secs(120))?));
    overdue_replies_from(&health, exit, relayer, healthy)?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );
    assert!(
        registry.write_off_dead().is_empty(),
        "no second SURB generation advance for the same death"
    );

    // Only a fresh reply revives the relayer and lets the cooldown start.
    health.revive_by_reply(&leg(&[relayer]), Instant::now());
    assert!(!health.reply_verdicts.contains_key(&key));
    assert!(!health.is_known_dead(&relayer));
    assert!(health.excluded_return_relayers(&exit).is_empty());
    assert!(health.probation_return_relayers(&exit).is_empty());
    registry
        .bumped
        .iter_mut()
        .for_each(|mut entry| *entry.value_mut() = old);
    registry.age_write_offs();
    assert!(registry.bumped.is_empty(), "the mark ages out after the revival");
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

/// A reply minted since one Exit's verdict lifts that verdict even when a newer verdict for another
/// Exit on the same relayer is newer than the reply.
#[test]
fn a_reply_should_lift_only_the_scoped_verdicts_it_was_minted_since() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit_x, exit_y, relayer] = [(); 3].map(|_| *OffchainKeypair::random().public());
    let (t_x, reply, t_y) = (
        ago(Duration::from_secs(20))?,
        ago(Duration::from_secs(10))?,
        ago(Duration::from_secs(5))?,
    );
    for (exit, since) in [(exit_x, t_x), (exit_y, t_y)] {
        health.insert_reply_verdict(
            exit_tag(&exit),
            relayer,
            ReplyVerdict {
                since,
                known_dead_since: since,
                confirmed: true,
                lapsed: false,
                probed: false,
                probe_wait: None,
                over: None,
            },
        );
    }
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit_x));
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit_y));

    health.revive_by_reply(&leg(&[relayer]), reply);
    assert!(
        !health.reply_verdicts.contains_key(&(exit_tag(&exit_x), relayer)),
        "the verdict the reply was minted since is lifted"
    );
    assert!(
        health.reply_verdicts.contains_key(&(exit_tag(&exit_y), relayer)),
        "the newer verdict of another Exit stays"
    );
    assert!(health.excluded_return_relayers(&exit_x).is_empty());
    assert_eq!(vec![relayer], health.excluded_return_relayers(&exit_y));

    health.revive_by_reply(&leg(&[relayer]), Instant::now());
    assert!(!health.reply_verdicts.contains_key(&(exit_tag(&exit_y), relayer)));
    assert!(!health.is_known_dead(&relayer));
    Ok(())
}

/// A scoped probe counted but wiped before a flush does not end the probation.
#[test]
fn a_scoped_probe_counted_before_a_wipe_should_not_end_the_probation() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, relayer] = [(); 2].map(|_| *OffchainKeypair::random().public());
    let key = (exit_tag(&exit), relayer);
    let since = ago(Duration::from_secs(60))?;
    health.insert_reply_verdict(
        exit_tag(&exit),
        relayer,
        ReplyVerdict {
            since,
            known_dead_since: since,
            confirmed: true,
            lapsed: true,
            probed: false,
            probe_wait: None,
            over: None,
        },
    );
    health.note_minted_scoped(exit_tag(&exit), &leg(&[relayer]));
    assert!(health.reply_verdicts.get(&key).is_some_and(|verdict| verdict.probed));

    health.probes_wiped();
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.lapsed && !verdict.probed),
        "the probe that was wiped is no probe"
    );
    assert_eq!(vec![relayer], health.probation_return_relayers(&exit));

    health.note_minted_scoped(exit_tag(&exit), &leg(&[relayer]));
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed && verdict.probe_wait.is_some())
    );
    Ok(())
}

/// A new generation takes a scoped probe with it and ends its wait, returning the relayer to probation.
#[test]
fn a_new_generation_for_a_session_should_end_the_wait_of_a_scoped_probe() -> anyhow::Result<()> {
    let registry = SurbRoundTripRegistry::default();
    let health = &registry.relayer_health;
    let [exit, relayer] = [(); 2].map(|_| *OffchainKeypair::random().public());
    let key = (exit_tag(&exit), relayer);
    let session = HoprPseudonym::random();
    let since = ago(Duration::from_secs(60))?;
    health.insert_reply_verdict(
        exit_tag(&exit),
        relayer,
        ReplyVerdict {
            since,
            known_dead_since: since,
            confirmed: true,
            lapsed: true,
            probed: false,
            probe_wait: None,
            over: None,
        },
    );
    health.note_minted_scoped(exit_tag(&exit), &leg(&[relayer]));
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| !verdict.lapsed && verdict.probe_wait.is_some_and(|until| until > Instant::now()))
    );

    registry.write_off_pending(&session, Instant::now());

    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.lapsed && verdict.probe_wait.is_none() && !verdict.probed),
        "its probe went with the stock"
    );
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&key)
            .is_some_and(|verdict| verdict.lapsed && !verdict.probed)
    );
    assert_eq!(vec![relayer], health.probation_return_relayers(&exit));
    Ok(())
}

/// Control: without the lapse, the relayer behind the judged one is never judged or excluded for the Exit.
#[test]
fn a_verdict_that_did_not_lapse_should_not_judge_the_relayer_behind_it() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, first, behind, healthy] = [(); 4].map(|_| *OffchainKeypair::random().public());
    overdue_over_two_hops(&health, exit, first, behind, healthy)?;
    let (first_key, tag) = judge_and_confirm_first(&health, &exit, first, behind)?;

    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&first_key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&first_key)
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );
    assert!(!health.reply_verdicts.contains_key(&(tag, behind)));
    assert_eq!(vec![first], health.excluded_return_relayers(&exit));
    Ok(())
}

/// A per-Exit verdict's lapse discards the spent reply races of every relayer on their waiting leg, so
/// relayers behind the verdict's relayer are not judged from evidence already spent.
#[test]
fn a_lapsed_verdict_should_clear_the_spent_races_of_relayers_behind_it() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, first, behind, healthy, other] = [(); 5].map(|_| *OffchainKeypair::random().public());
    overdue_over_two_hops(&health, exit, first, behind, healthy)?;
    let (first_key, tag) = judge_and_confirm_first(&health, &exit, first, behind)?;

    // Flush 3: the verdict lapses into probation for this Exit; its overdue evidence is spent.
    health.reply_verdicts.get_mut(&first_key).context("verdict")?.since =
        ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&first_key)
            .is_some_and(|verdict| verdict.lapsed)
    );
    assert!(!health.reply_verdicts.contains_key(&(tag, behind)));

    // Flush 4: the same overdue replies must not judge the relayer behind now that the first hop no
    // longer explains them.
    health.refresh(4);
    assert!(
        !health.reply_verdicts.contains_key(&(tag, behind)),
        "the relayer behind the lapsed first hop was judged from the spent evidence (behind lapsed = {:?}, excluded = \
         {:?})",
        health.reply_verdicts.get(&(tag, behind)).map(|verdict| verdict.lapsed),
        health.excluded_return_relayers(&exit),
    );
    assert_eq!(vec![first], health.excluded_return_relayers(&exit));
    assert_eq!(
        1,
        health
            .reply_verdicts
            .iter()
            .filter(|entry| entry.key().0 == tag)
            .count(),
        "the relayer behind did not consume the per-Exit verdict cap"
    );
    assert_eq!(
        0,
        health.relayers.get(&behind).map_or(0, |history| history.open.len()),
        "the spent races are cleared from the relayer behind as well"
    );

    // A genuine second black hole for the same Exit is still accepted under the cap.
    overdue_replies_from(&health, exit, other, healthy)?;
    health.refresh(4);
    assert!(
        health.reply_verdicts.contains_key(&(tag, other)),
        "the per-Exit verdict cap still has room for a genuine black hole"
    );
    assert_eq!(
        2,
        health
            .reply_verdicts
            .iter()
            .filter(|entry| entry.key().0 == tag)
            .count()
    );
    Ok(())
}

/// Helper to insert a confirmed per-Exit verdict directly, for tests that only care about the
/// verdict's lifecycle or cap.
fn confirmed_reply_verdict(since: Instant, lapsed: bool) -> ReplyVerdict {
    ReplyVerdict {
        since,
        known_dead_since: since,
        confirmed: true,
        lapsed,
        probed: false,
        probe_wait: None,
        over: None,
    }
}

/// A relayer on both legs over the same hop holds no race, so a flat-hop verdict relayer explains
/// races owned by the relayer behind it. Their lapse must clear those races too, or the relayer
/// behind is judged from evidence already spent.
#[test]
fn a_lapsed_flat_hop_verdict_should_clear_the_races_it_explained_without_owning() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, shared, behind, healthy, home_exit] = [(); 5].map(|_| *OffchainKeypair::random().public());
    for _ in 0..MIN_RACES {
        health.record(
            healthy,
            Race {
                at: ago(Duration::from_secs(10))?,
                margin: 0.05,
                winning_round_trip: ROUND_TRIP.as_secs_f64(),
            },
        );
    }
    // `shared`'s own overdue replies.
    for seed in 1..=MIN_RACES as u8 {
        health.open_race_to(
            exit_tag(&exit),
            &leg(&[shared]),
            id(seed.into()),
            &leg(&[healthy]),
            ROUND_TRIP,
        );
    }
    // Replies on [shared, behind] whose partner came home over [shared, home_exit]: `shared` cancels
    // out, so only `behind` holds their races.
    for seed in 10..10 + MIN_RACES as u8 {
        health.open_race_to(
            exit_tag(&exit),
            &leg(&[shared, behind]),
            id(seed.into()),
            &leg(&[shared, home_exit]),
            ROUND_TRIP,
        );
    }
    let at = ago(Duration::from_secs(5))?;
    for relayer in [shared, behind] {
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history.open.values_mut().for_each(|race| race.at = at);
        }
    }
    health.record_reply();

    let tag = exit_tag(&exit);
    health.refresh(4);
    assert!(health.reply_verdicts.contains_key(&(tag, shared)));
    assert!(!health.reply_verdicts.contains_key(&(tag, behind)));
    assert_eq!(
        MIN_RACES,
        health.relayers.get(&behind).map_or(0, |history| history.open.len()),
        "the shared-hop races live on the relayer behind"
    );

    health.reply_verdicts.get_mut(&(tag, shared)).context("verdict")?.since =
        ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&(tag, shared))
            .is_some_and(|verdict| verdict.confirmed && !verdict.lapsed)
    );

    health.reply_verdicts.get_mut(&(tag, shared)).context("verdict")?.since =
        ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    health.refresh(4);
    assert!(
        health
            .reply_verdicts
            .get(&(tag, shared))
            .is_some_and(|verdict| verdict.lapsed)
    );
    assert_eq!(
        0,
        health.relayers.get(&behind).map_or(0, |history| history.open.len()),
        "the lapse clears the races explained by the flat-hop relayer"
    );
    health.refresh(4);
    assert!(
        !health.reply_verdicts.contains_key(&(tag, behind)),
        "the relayer behind is not judged from the spent shared-hop races"
    );
    Ok(())
}

/// Two lapsed verdicts must not keep both cap slots for good; the oldest makes way for a genuine
/// new black hole, while two active verdicts still fill the cap.
#[test]
fn lapsed_verdicts_should_not_hold_the_per_exit_cap_slots() -> anyhow::Result<()> {
    let health = RelayerHealth::default();
    let [exit, stale_old, stale_new, third, healthy] = [(); 5].map(|_| *OffchainKeypair::random().public());
    let tag = exit_tag(&exit);
    let old = ago(REPLY_VERDICT_TTL + Duration::from_secs(20))?;
    let newer = ago(REPLY_VERDICT_TTL + Duration::from_secs(10))?;
    health.insert_reply_verdict(tag, stale_old, confirmed_reply_verdict(old, true));
    health.insert_reply_verdict(tag, stale_new, confirmed_reply_verdict(newer, true));

    overdue_replies_from(&health, exit, third, healthy)?;
    health.refresh(4);
    assert!(
        health.reply_verdicts.contains_key(&(tag, third)),
        "a genuine new black hole gets a slot by evicting a lapsed verdict"
    );
    assert!(
        !health.reply_verdicts.contains_key(&(tag, stale_old)),
        "oldest lapsed is evicted"
    );
    assert!(
        health.reply_verdicts.contains_key(&(tag, stale_new)),
        "newer lapsed stays"
    );
    assert_eq!(
        2,
        health
            .reply_verdicts
            .iter()
            .filter(|entry| entry.key().0 == tag)
            .count()
    );

    let health = RelayerHealth::default();
    let [exit, first, second, third, healthy] = [(); 5].map(|_| *OffchainKeypair::random().public());
    let tag = exit_tag(&exit);
    let now = Instant::now();
    health.insert_reply_verdict(tag, first, confirmed_reply_verdict(now, false));
    health.insert_reply_verdict(tag, second, confirmed_reply_verdict(now, false));
    overdue_replies_from(&health, exit, third, healthy)?;
    health.refresh(4);
    assert!(
        !health.reply_verdicts.contains_key(&(tag, third)),
        "two active verdicts keep the cap"
    );
    assert!(health.reply_verdicts.contains_key(&(tag, first)));
    assert!(health.reply_verdicts.contains_key(&(tag, second)));
    Ok(())
}

/// An active per-Exit verdict hides its scoped `0.0` from the graph, but once it lapses the node-wide
/// health is published again, including recovery to `1.0`.
#[tokio::test]
async fn a_lapsed_reply_verdict_should_let_node_wide_health_recover_in_the_graph() -> anyhow::Result<()> {
    let me = *OffchainKeypair::random().public();
    let [exit, slow, fast, other_exit] = [(); 4].map(|_| *OffchainKeypair::random().public());
    let graph = ChannelGraph::new(me);
    for node in [exit, slow, fast, other_exit] {
        graph.add_node(node);
    }
    graph.add_edge(&me, &slow)?;
    graph.add_edge(&exit, &slow)?;
    let registry = SurbRoundTripRegistry::default();
    let health = registry.relayer_health();
    let now = Instant::now();
    for _ in 0..MIN_RACES {
        health.record(
            slow,
            Race {
                at: now,
                margin: 0.666,
                winning_round_trip: ROUND_TRIP.as_secs_f64(),
            },
        );
        health.record(
            fast,
            Race {
                at: now,
                margin: 0.0,
                winning_round_trip: ROUND_TRIP.as_secs_f64(),
            },
        );
    }
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    let published = graph.edge(&me, &slow).and_then(|edge| edge.health());
    assert!(
        published.is_some_and(|health| (0.2..0.4).contains(&health)),
        "node-wide health ~0.3 is published: {published:?}"
    );

    let tag = exit_tag(&exit);
    health.insert_reply_verdict(tag, slow, confirmed_reply_verdict(now, false));
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    assert_eq!(
        published,
        graph.edge(&me, &slow).and_then(|edge| edge.health()),
        "an active per-Exit verdict hides its scoped 0.0"
    );

    health.reply_verdicts.get_mut(&(tag, slow)).context("verdict")?.since =
        ago(REPLY_VERDICT_TTL + Duration::from_secs(1))?;
    if let Some(mut history) = health.relayers.get_mut(&slow) {
        history.races.clear();
    }
    if let Some(mut history) = health.relayers.get_mut(&fast) {
        history.races.clear();
    }
    refresh_relayer_health(&registry, &graph, 4, 1.0, || async {}).await;
    assert!(
        health
            .reply_verdicts
            .get(&(tag, slow))
            .is_some_and(|verdict| verdict.lapsed)
    );
    let after = graph.edge(&me, &slow).and_then(|edge| edge.health());
    assert!(
        after.is_none_or(|health| health > 0.99),
        "recovery to 1.0 clears the node-wide health, got {after:?}"
    );
    Ok(())
}

/// Another Exit's standing verdict on the same relayer must not keep a session's bump mark in this
/// Exit's cooldown alive past `REBUMP_COOLDOWN`.
#[test]
fn another_exits_verdict_should_not_extend_a_bump_mark_past_its_cooldown() -> anyhow::Result<()> {
    let registry = SurbRoundTripRegistry::default();
    let health = &registry.relayer_health;
    let [exit_x, exit_y, relayer] = [(); 3].map(|_| *OffchainKeypair::random().public());
    let (tag_x, tag_y) = (exit_tag(&exit_x), exit_tag(&exit_y));
    let session = HoprPseudonym::random();
    let since = ago(Duration::from_secs(20))?;
    for tag in [tag_x, tag_y] {
        health.insert_reply_verdict(tag, relayer, confirmed_reply_verdict(since, false));
    }
    registry.pending.insert(
        id(1),
        pending_at(session, tag_x, relayer, ago(Duration::from_secs(30))?),
    );
    assert_eq!(
        vec![session],
        registry.write_off_dead(),
        "X's verdict bumps the session"
    );
    assert!(registry.bumped.contains_key(&(session, relayer, tag_x)));

    assert!(health.remove_reply_verdict((tag_x, relayer)).is_some());
    assert!(health.is_known_dead_for(tag_y, &relayer));
    assert!(!health.is_known_dead_for(tag_x, &relayer));

    let old = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
    for mut entry in registry.bumped.iter_mut() {
        if entry.key().2 == tag_x {
            *entry.value_mut() = old;
        }
    }
    registry.age_write_offs();
    assert!(
        !registry.bumped.contains_key(&(session, relayer, tag_x)),
        "Y's verdict must not extend X's bump mark"
    );

    health.insert_reply_verdict(tag_x, relayer, confirmed_reply_verdict(Instant::now(), false));
    registry.pending.insert(
        id(2),
        pending_at(session, tag_x, relayer, ago(Duration::from_secs(10))?),
    );
    assert_eq!(
        vec![session],
        registry.write_off_dead(),
        "a new death for X after its cooldown bumps the session again"
    );
    Ok(())
}
