//! Turns SURB round-trips into edge telemetry for the network graph.
//!
//! A SURB rides a forward path to reach its destination and carries a return path for the reply to
//! come back on. When the reply arrives, that is proof both legs passed end to end -- evidence the
//! graph already wants, produced by traffic a session was sending anyway. Unlike a probe it costs
//! no extra packets and accrues at data rates, which is what lets a dead relayer be noticed in
//! seconds rather than after a probe success rate has moved behind a path cache.
//!
//! # Why one layer owns both directions
//!
//! Minting and consuming happen at opposite ends of the pipeline, but only together do they mean
//! anything: the mint says what was expected, the reply says what was observed. Wrapping both codec
//! halves keeps the SURB-to-path association private to this module, so nothing below has to carry
//! a path identity it has no other use for.
//!
//! # Mitigations driven from here
//!
//! Each names its trigger, its effect, its setting and what it must not work against.
//!
//! - **Relayer health.** Trigger: a relayer losing reply races (two SURBs of one packet, different return paths) by
//!   more than a round trip. Effect: its health in the graph scales every edge into it, so forward and return paths
//!   through it are drawn less. Settings: `HoprProtocolConfig::latency_race_memory`,
//!   `HoprProtocolConfig::relayer_health_weight` (`0` off). Must not fight: the return-path temper, which flattens it
//!   along with path quality.
//! - **Dead verdict.** Trigger: at least `MIN_RACES` replies trailing their partners by more than any race settled by a
//!   relayer on their leg, none home through the relayer since, and a reply home through some relayer after the first
//!   of them fell due. A reply is overdue only while others are delivering: a pause in the replier's stream, or an
//!   outage of every return relayer, leaves nothing arriving and so nothing overdue, however long the replies stay out.
//!   A relayer that has settled too few races to have a margin of its own borrows the bar of the best-measured relayer,
//!   raised to whatever its own settled races measure, and none is judged while no relayer has one; its own races that
//!   expired open are booked as lost and are not replies that came home, so they do not reset the clock. Of the
//!   relayers the same overdue replies point at, the one that explains the most of them is taken, the one further up
//!   their legs if two explain the same, and two that the replies do not tell apart wait for a reply that does
//!   (`explain_away`). A relayer has two hops: from the counterparty, where it is a leg's first relayer, and from
//!   another relayer, whichever that is. One the counterparty can no longer reach still delivers behind other relayers,
//!   which says nothing about the replies sent to it directly: a relayer that delivers over one hop is judged over the
//!   other on `MIN_RACES_OVER_ONE_HOP` replies with none home over that hop since, is only suspected at first, and
//!   judged when the next flush finds the hop still silent (`RelayerHealth::has_stood`). Effect: health `0`, the walk
//!   prunes it. A verdict is lifted by a reply coming home through the relayer, over the hop it is about if it was
//!   reached while the other delivered, not by time. From the moment the verdict is acted on (`VERDICT_CONFIRMATION`),
//!   only a reply on a SURB minted after it counts: the late replies a slow relayer still delivers are what the verdict
//!   was about, not news that it ended (`RelayerHealth::is_fresh_for`). Once no reply through it is out any more (about
//!   `PENDING_SURB_TTL`) the condition lapses, and the relayer goes on *probation*: published at `PROBATION_HEALTH`,
//!   which weighted selection all but never draws while the planner's exploration still does, and that draw is the
//!   probe. Probation lasts until a probe is out: once a SURB has been minted through the relayer, the next flush puts
//!   it back to dead, without a new SURB generation, for a wait of `PROBE_WAIT` (`PENDING_SURB_TTL`), after which the
//!   verdict lapses into probation again. A probe is a SURB the counterparty holds, so a new SURB generation takes it
//!   along: the wait of a relayer whose probe is out then ends at once, and it is probed again
//!   (`RelayerHealth::probes_wiped`). A probe is minted after the verdict, so a probe reply home through it revives it
//!   whenever it comes, to the health its lost races leave it, so gradually; a probe that goes missing leaves it where
//!   it is. Must not fight: common-mode outages, where no partner gets home and nothing is judged.
//! - **Invalid SURBs.** Trigger: a dead verdict, or probation. Effect: each session is told how many SURBs in its
//!   counterparty's store run through that relayer; the balancer subtracts them from its level and sends replacements.
//!   A lapsed verdict is only a timeout and the counterparty still holds the SURBs, probe SURBs included, so the
//!   write-off outlives it; each written-off SURB counts as held only until `WRITE_OFF_HORIZON`, the time the
//!   counterparty needs to spend it, and a reply through the relayer that revives it (one on a SURB minted after the
//!   verdict, see `RelayerHealth::is_fresh_for`) or the end of the session ends the write-off sooner. A session's count
//!   is dropped when its SURB generation is advanced, though: the wipe takes the SURBs it counted, and from then on it
//!   counts only the probes minted since. Must not fight: flow control, which keeps the raw level so the replacements
//!   are not throttled.
//! - **Fresh SURB generation.** Trigger: a dead verdict that held for a second flush (`VERDICT_CONFIRMATION`) reaching
//!   a session for the first time, at most once per (session, relayer) while the relayer is known dead, and per
//!   `REBUMP_COOLDOWN` after it is revived. Effect: the session's SURB generation advances, so the counterparty drops
//!   its whole stock on its next push, the dead SURBs it cannot recognise along with the rest, and the balancer refills
//!   from empty, paced; the session's write-off goes with the stock it counted. Probation is not a new verdict: a pair
//!   bumped in this death is not bumped again until a reply revives the relayer, so one that dies again on probation
//!   costs the session nothing more. Only stock advances a generation: a SURB minted after its relayer was already
//!   known dead is a probe, written off without one, also in a session the wipe never reached. Must not fight: the
//!   cooldown, since each advance costs the counterparty everything it holds, and a PIX cycle can absorb only so many
//!   such losses.
//! - **Lost neighbour.** Trigger: our own connection drops. Effect: re-plan only; the graph's connection status already
//!   rejects that edge, so its SURBs are not invalidated.
//!
//! With `HoprProtocolConfig::relayer_health_weight` at `0` none of these acts, except the lost-neighbour re-plan.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use dashmap::{DashMap, DashSet};
use hopr_api::{
    graph::{ForwardAndReturnPath, MeasurableEdge, MeasurablePath, MeasurablePeer, NetworkGraphView, SurbTelemetry},
    types::{
        crypto::{prelude::*, types::OffchainPublicKey},
        internal::prelude::*,
    },
};
use hopr_crypto_packet::{HoprSurb, prelude::PacketSignals};
use hopr_protocol_app::prelude::{ReservedTag, Tag};
use hopr_protocol_hopr::{
    IncomingPacket, IncomingPacketError, MAXIMUM_PENDING_SURB_MAX_BYTES, MINIMUM_PENDING_SURB_MAX_BYTES,
    OutgoingPacket, PacketDecoder, PacketEncoder,
};
use hopr_transport_session::{SET_ASIDE_ABSENCE_DELAY, SET_ASIDE_NOTICE_SPACING};

use crate::{
    observer::{TransportEvent, TransportObserver},
    protocol::{forward_receipts::ForwardReceipts, surb_map::RandomEvictionMap},
};

/// Slots in a [`PathId`], and therefore the longest leg that can be reported.
pub(crate) const PATH_ID_SLOTS: usize = 5;

/// How long a race stays open: a reply still out this long after its partner came home is lost.
///
/// Generous relative to a round-trip, because expiring a reply that is merely slow would count a
/// success as a loss. It also sets the pace of everything measured from a verdict: the lapse into
/// probation and the re-bump cooldown.
const PENDING_SURB_TTL: Duration = Duration::from_secs(60);

/// How long a minted SURB stays eligible to be matched with its reply.
///
/// Not [`PENDING_SURB_TTL`]: a FIFO replier spends its oldest SURB first, so a reply comes home on a
/// SURB minted about `stock / reply rate` earlier — 128 s for the deployed 19 264-SURB stock at 150
/// replies per second, and more for a quiet session. Expiring the association at the race timeout
/// left every reply of such a session unmatched: no race, no reply evidence, no verdict and no
/// SURB generation advance, while its Exit spent a dead relayer's SURBs into the void. The map holds
/// what is outstanding at the counterparty, so its size is bounded by the stock and the loss rate,
/// not by this horizon; the byte budget of [`SurbRoundTripRegistry::with_budget`] bounds it. The
/// horizon is enforced by [`SurbRoundTripRegistry::expire_step`], which the flush runs every tick.
const PENDING_SURB_HORIZON: Duration = Duration::from_secs(15 * 60);
const _: () = assert!(PENDING_SURB_HORIZON.as_secs() >= 10 * PENDING_SURB_TTL.as_secs());
// Expiry can never orphan a live race. Every race is opened by updating the record it waits on, and an update
// restarts that record's horizon (`RandomEvictionMap::update`), so the record outlives the race by about
// `PENDING_SURB_HORIZON - PENDING_SURB_TTL`, whatever its age at the time: the assertion above is what makes
// that margin large. A leg in `written_off_legs` is inserted at write-off time, after the race opened, so it
// has a fresh horizon too.

/// How long a SURB written off through a relayer known dead keeps counting as held by the
/// counterparty, and therefore as invalid.
///
/// The counterparty spends what it holds within the time it takes its stock to turn over, after
/// which a written-off SURB is gone and counting it on only makes the balancer over-produce.
/// Counted for good, the probes through a relayer on probation grew the count without bound
/// (26 per second at production dimensions: twice the target in 13 minutes, and the balancer at its
/// ceiling within the hour). Two race timeouts cover the turnover at the production rate (48 s for
/// the deployed stock at 400 replies a second) and most of it in a quiet Session (128 s at 150);
/// what a slower Session's count misses is bounded by the probe rate limit, a probe a second.
const WRITE_OFF_HORIZON: Duration = Duration::from_secs(2 * 60);

/// How long after a relayer is revived, and no longer known dead, the session that was advanced for its
/// verdict is not advanced again for it: twice [`PENDING_SURB_TTL`], counted from the revival.
///
/// While the relayer is known dead, dead or on probation, the pair is never advanced twice, however
/// long that lasts: the mark of the advance stays until the relayer is revived by a reply, and every
/// pass that still finds the relayer known dead moves its time on, so that the cooldown starts at the
/// revival and not at the advance. This is the guard for what follows a revival: a reply that came
/// home through the relayer ends the verdict, and a relayer that is still dead after all is judged
/// dead anew, which must not cost the counterparty its whole stock a second time right after the
/// revival, however long the death before it lasted.
const REBUMP_COOLDOWN: Duration = Duration::from_secs(2 * 60);
const _: () = assert!(REBUMP_COOLDOWN.as_secs() == 2 * PENDING_SURB_TTL.as_secs());

/// The health published for a relayer on probation: a millionth. It stays there only until a probe is out
/// (see [`PROBE_WAIT`]).
///
/// A relayer whose dead verdict has lapsed is not trusted again until a reply that is news about it comes home
/// through it, one on a SURB minted after the verdict (see `RelayerHealth::is_fresh_for`).
/// The graph scales every edge into it by this, so weighted selection draws it far less than a healthy
/// relayer, while the planner's uniform exploration (`return_path_exploration`, 10 % by default) still
/// draws it as a candidate: that draw is the probe, and a reply on it revives the relayer. Not `0`, which
/// the graph prunes, and nothing would ever probe a pruned relayer. After the `relayer_health_weight`
/// exponent it stays at a thousandth of a healthy candidate's weight for weights of one half and up (a
/// millionth to the power one half is a thousandth), so that an ordinary weighted draw all but never takes it
/// and the probe comes from the planner's exploration, and `0` switches it off with the rest of the health.
const PROBATION_HEALTH: f64 = 1e-6;

/// How long a relayer stays dead after a probe went out through it, before its verdict lapses into
/// probation again: one [`PENDING_SURB_TTL`].
///
/// A probe is a SURB the counterparty holds and spends oldest-first on reply data like any other, about one
/// stock turnover after it was minted, so every probe through a relayer that is still dead costs the Session
/// one reply. Left on probation, such a relayer was drawn for as long as it stayed dead (hoprnet#8750).
/// Measured on a cluster with the link between the replier and one of its three return relayers cut for six
/// minutes, at 200 replies a second: 1 000 to 1 300 replies lost, four a second from the first probation on,
/// a few percent of a VPN's downstream, which TCP inside the tunnel answers with a throughput collapse.
///
/// The price is paid when the relayer comes back. It is found by the next probe the counterparty spends, so
/// up to one wait later, not within seconds, which is why the wait is no longer than the time a verdict takes
/// to lapse in the first place.
const PROBE_WAIT: Duration = PENDING_SURB_TTL;

/// How long a dead verdict must have held before it is acted on: the write-off and the SURB generation
/// advance wait for the next flush to find the relayer still dead.
///
/// The flush runs once a second (`surb_flush_interval`). A verdict reaches the graph at once, so the
/// planner steers around the relayer from the same flush; but a relayer that is merely the slowest in
/// its session's first seconds — judged against a bar borrowed from the fastest, with no history of its
/// own — is revived by its own late replies a fraction of a second later, and a bump on that verdict
/// wipes the counterparty's whole stock for nothing. Measured: one such wipe per ~7 scenario runs, always
/// at cold start, always the same relayer. Waiting one flush costs a dead relayer one more second of
/// replies into the void and costs a slow one nothing.
///
/// A relayer that still delivers over its other hop is not even judged at the first of the two flushes,
/// only suspected: see [`RelayerHealth::has_stood`].
pub(crate) const VERDICT_CONFIRMATION: Duration = Duration::from_millis(900);

/// A (session, relayer) pair.
type SessionRelayer = (HoprPseudonym, OffchainPublicKey);

/// What a session's counterparty says about a relayer the Entry judges dead (see `SurbRoundTripRegistry::write_off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cover {
    /// It has set exactly this relayer aside, and said so within the freshness: `first` is the first notice of the
    /// streak, `last` the latest.
    Named { first: Instant, last: Instant },
    /// Its notices naming the relayer stopped (none within the freshness); `first` and `last` are the first and the
    /// last notice of the streak. A streak also breaks on lost notices, so the lease judges whether this is a take-back
    /// (see `check_leases`).
    Ended { first: Instant, last: Instant },
    /// It has said nothing about this relayer, but has shown that it sends notices: one may be on its way.
    Capable,
    /// It has said nothing and sends no notices.
    Unknown,
}

/// The cap of the Exit's `hold`: the longest it keeps a silent relayer's SURBs aside before it purges them.
const HOLD_MAX: Duration = crate::config::MAX_RETURN_RELAYER_HOLD;

/// How long after the lease's onset the relayer must still be named for the cover to be final: `HOLD_MAX` plus one
/// notice spacing, so that jitter on a take-back at the end of the hold is not read as given up.
const LEASE_FINAL_AFTER: Duration = Duration::from_secs(HOLD_MAX.as_secs() + SET_ASIDE_NOTICE_SPACING.as_secs());

/// What a covered (session, relayer) pair keeps, to be looked at again: the cover is a lease (see `write_off`).
#[derive(Debug, Clone)]
struct CoverLease {
    /// When the counterparty first named the relayer in the set-aside the pair was covered on. A streak named again
    /// after `absent` is a new set-aside and moves it.
    onset: Instant,
    /// The latest instant the relayer is known to have been named: the last notice of the streak (not the pass
    /// instant), or of an ended streak. Starts at the last notice the covering pass found.
    last_named: Instant,
    /// A pass found the notices absent for longer than `SET_ASIDE_ABSENCE_DELAY` while the lease was undecided: a
    /// streak that is named again after it is a new set-aside (so is one whose first notice is that long after the
    /// last notice the lease saw, whether or not a pass found the gap).
    absent: bool,
    /// The pair's SURBs the cover moved, and the session's pending SURBs at the cover: the relayer's share of its
    /// stock.
    through: u64,
    stock: u64,
    /// When the last reply came home on a SURB of the session whose first relayer is this relayer.
    last_home: Option<Instant>,
    /// Replies on the session's other SURBs since the cover, and as of the last pass that found the streak named.
    others: u64,
    others_mark: u64,
    /// When the death this lease covers began (`RelayerHealth::known_dead_since`): a lease belongs to that one death.
    death: Instant,
    /// The lease is decided: the replies settled it, the streak ran to its end, or it was given up. It is not looked
    /// at any more, and the pair stays covered (and in `bumped`) for the rest of the death, or until the session's
    /// generation advances.
    settled: bool,
}

impl CoverLease {
    /// Takes in a notice newer than the last one the lease saw, or the notices a pass reads as still named: a streak
    /// that is named again after `absent`, or whose first notice is `SET_ASIDE_ABSENCE_DELAY` or more after the last
    /// notice the lease saw, is a new set-aside (the onset moves, and finality counts from it).
    ///
    /// The snapshot of other replies moves with it, up to the freshness after the last notice: the take-back lies
    /// between that notice and the next slot, so the replies of those seconds are left out, the safe side. A pass that
    /// learns of a later notice only after its streak ended moves it at that pass: the replies until then are left out
    /// too, so after a stall of 5 s or more a withdrawal waits for replies after it (the safe side; a session that
    /// then goes quiet is given up at `WRITE_OFF_HORIZON`).
    fn see_streak(&mut self, first: Instant, last: Instant, pair: &SessionRelayer) {
        if self.absent || first.saturating_duration_since(self.last_named) >= SET_ASIDE_ABSENCE_DELAY {
            self.onset = first;
            self.absent = false;
            self.last_named = first;
            tracing::debug!(
                pseudonym = %pair.0,
                relayer = %pair.1,
                "the counterparty names the relayer again: a new set-aside"
            );
        }
        self.others_mark = self.others;
        // The relayer is known to have been named at its last notice, not at the pass: the record says `Named` for
        // the freshness after it.
        self.last_named = self.last_named.max(last);
    }
}

/// A change of a session's production the registry wants the transport to make (see
/// [`take_pause_events`](SurbRoundTripRegistry::take_pause_events)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseEvent {
    /// The session produces no SURBs (but for distress and a silence) until the instant: one of its pairs waits for a
    /// notice. A pair that leaves the stock without a notice or an advance (its relayer revived, its SURBs came home)
    /// sends no `Resume`: the pause ends at the instant.
    Pause { session: HoprPseudonym, until: Instant },
    /// A pair of the session was covered after waiting, and none else waits: it produces again.
    Resume { session: HoprPseudonym },
}

/// A pair the counterparty names, as `pairs_covered_now` finds it.
#[derive(Debug, Clone, Copy)]
struct NamedPair {
    /// The first notice of the streak.
    first: Instant,
    /// The last notice of the streak.
    last: Instant,
    /// The pair was marked by a cover whose lease is gone with its death, and is covered again for a new one.
    again: bool,
}

/// Replies through its relayer (at its share of the stock when covered) a covered pair is owed before replies on the
/// session's other SURBs can withdraw the cover: four, and at least [`LEASE_MIN_OTHERS`] others.
const LEASE_DUE_THROUGH: u64 = 4;
/// The fewest replies on a session's other SURBs that can withdraw a cover.
const LEASE_MIN_OTHERS: u64 = 8;

/// How long before the onset a SURB can have been minted and still be among the ones the counterparty purged: a mixing
/// delay, 2 s. A later one may have reached it after the purge and is held until it comes up and is refused.
///
/// The accounting cannot know that the covered SURBs stay in the Exit's reported level for its hold (the usable stock
/// is overestimated by the relayer's part for at most the hold), nor that a late first notice (up to a normal period,
/// 15 s, when the period is not degraded) moves the onset late, so SURBs minted in that time before the purge count as
/// written off.
const COVER_ONSET_SLACK: Duration = Duration::from_secs(2);

/// Expected/observed counts for one pair of legs, accumulated between flushes.
///
/// Both are monotonic within an interval, so recording is a pair of relaxed atomic adds on the
/// packet hot path -- no lock, no allocation.
#[derive(Debug, Default)]
pub struct SurbRoundTripCounters {
    expected: AtomicU64,
    observed: AtomicU64,
}

impl SurbRoundTripCounters {
    fn record_expected(&self, count: u64) {
        self.expected.fetch_add(count, Ordering::Relaxed);
    }

    fn record_observed(&self, count: u64) {
        self.observed.fetch_add(count, Ordering::Relaxed);
    }

    /// Takes both counts, resetting them to zero.
    fn take(&self) -> (u64, u64) {
        (
            self.expected.swap(0, Ordering::Relaxed),
            self.observed.swap(0, Ordering::Relaxed),
        )
    }
}

/// A SURB written off through a dead relayer: when, which ages the write-off out, and when the SURB was minted,
/// which tells the generation it belongs to.
#[derive(Debug, Clone, Copy)]
struct WriteOff {
    at: Instant,
    minted_at: Instant,
}

/// Round-trip counts keyed by the legs they were observed over.
///
/// Batching is not an optimisation here but a requirement: recording an edge takes a write lock on
/// the whole graph, a packet carries several SURBs, and a session at 0.5 MB/s moves hundreds of
/// packets a second -- reporting per event would contend the graph thousands of times a second.
#[derive(Clone)]
pub struct SurbRoundTripRegistry {
    destinations: Arc<DashMap<ForwardAndReturnPath, OffchainPublicKey>>,
    observer: Option<TransportObserver>,
    inner: Arc<DashMap<ForwardAndReturnPath, Arc<SurbRoundTripCounters>>>,
    /// Per-relayer health from reply races, published into the graph.
    relayer_health: Arc<RelayerHealth>,
    /// Every outstanding SURB, shared by both codec halves.
    ///
    /// Minting happens on the encoder and the reply arrives at the decoder, so this **must** be one map
    /// shared by both. Giving each half its own leaves every lookup missing and silently discards the
    /// entire observation side of the metric.
    pending: Arc<RandomEvictionMap<PendingSurb>>,
    /// Per session, SURBs written off because their return path runs through a relayer known dead, by
    /// that relayer, even though the counterparty may still hold them. Kept while the relayer stays
    /// known dead (a lapsed verdict only times out, the write-off outlives it), but dropped when the
    /// session's generation is advanced: the counterparty drops the stock the count stood for, and
    /// what is counted afterwards is only the SURBs through the relayer minted since, the probes.
    /// Each entry holds its SURBs' write-offs, oldest first, aged out after `WRITE_OFF_HORIZON`; the count is
    /// their number.
    written_off: Arc<DashMap<HoprPseudonym, HashMap<OffchainPublicKey, VecDeque<WriteOff>>>>,
    /// When a dead verdict last made [`write_off_dead`](Self::write_off_dead) report a session for a
    /// relayer, so that the same pair is not reported again. Kept for as long as the relayer is known
    /// dead, and for `REBUMP_COOLDOWN` after it is not, so a pair advanced in this death stays
    /// advanced, and a quick re-death after a revival is not advanced again either.
    bumped: Arc<DashMap<(HoprPseudonym, OffchainPublicKey), Instant>>,
    /// The pairs in `bumped` handled without advancing the SURB generation because the counterparty had the relayer
    /// set aside (see `write_off`). Kept while the relayer is known dead since the same instant as at the cover
    /// (one death, `CoverLease::death`), and until the session's generation advances (its stock is gone).
    covered_pairs: Arc<DashMap<(HoprPseudonym, OffchainPublicKey), CoverLease>>,
    /// The pairs in `bumped` whose mark a cover made: asked about again at a new death (see `pairs_covered_now`). A
    /// subset of `bumped`; dropped with the mark, a withdrawn lease, a bump of the session and the session.
    cover_marks: Arc<DashSet<SessionRelayer>>,
    /// The SURBs a cover moved out of `pending`, with their session, so that a reply on one counts as a reply through
    /// the relayer for the lease. Removed with the reply, when its leg is removed or evicted, and when no lease of its
    /// session is undecided; bounded by the covered stock. Empty, with no work on the reply path, while no lease is
    /// undecided.
    covered_ids: Arc<DashMap<HoprSurbId, HoprPseudonym>>,
    /// How many leases are undecided: the one load the reply path makes while none is.
    unsettled_leases: Arc<AtomicUsize>,
    /// The relayers of each session's undecided leases.
    leases_of: Arc<DashMap<HoprPseudonym, Vec<OffchainPublicKey>>>,
    /// Leases withdrawn since the last [`take_covered_withdrawals`](Self::take_covered_withdrawals), for the metric:
    /// one per (session, relayer) pair.
    covered_withdrawals: Arc<AtomicU64>,
    /// What the transport has to do to sessions' production, in order; see [`PauseEvent`].
    pause_events: Arc<parking_lot::Mutex<Vec<PauseEvent>>>,
    /// The pairs of a verdict left alone while the Entry waits for the counterparty's notice, with the flush that
    /// first found each ready. Dropped when the pair is handled, and once its relayer is not known dead and
    /// `REBUMP_COOLDOWN` has passed.
    waiting_pairs: Arc<DashMap<(HoprPseudonym, OffchainPublicKey), Instant>>,
    /// How long a verdict is left alone for a notice; zero is no wait. See
    /// [`with_notice_wait`](Self::with_notice_wait).
    notice_wait: Duration,
    /// Covered write-offs since the last [`take_covered_write_offs`](Self::take_covered_write_offs), for the metric.
    covered_write_offs: Arc<AtomicU64>,
    /// The return legs of SURBs written off or wiped, for as long as a SURB is remembered.
    ///
    /// Writing a SURB off takes it out of `pending`, but the counterparty still holds it and may spend
    /// it: the reply of a probe through a relayer on probation arrives after the write-off, and a
    /// wiped stock is spent until the new generation reaches the counterparty. Recognising it here is
    /// what lets a reply home lift the verdict or the probation of the relayers on its leg. With each leg
    /// goes the SURB's mint time: a reply on a SURB older than a verdict already acted on is not news
    /// about that relayer (see `RelayerHealth::is_fresh_for`).
    ///
    /// Bounded like `pending`, by the same byte budget, so the pair uses up to twice the budget when
    /// both fill; it evicts at random for the same reason: a leg is looked up once, when the reply of a
    /// SURB the counterparty still held comes home, and by age or recency that would be the leg looked
    /// up next. A leg it could not hold leaves a reply home finding nothing, which then cannot lift the
    /// verdict of its relayers, but it is no loss of the pending map: the wipe or write-off that put it
    /// here has already settled what the counterparty held, so such an eviction is not counted in
    /// [`take_pending_lost`](Self::take_pending_lost).
    written_off_legs: Arc<RandomEvictionMap<(ReturnRelayers, Instant)>>,
    /// Held across each write-off's snapshot and walk, so two walks cannot both settle one SURB.
    write_off_walk: Arc<parking_lot::Mutex<()>>,
    /// Records `pending` could not hold and evicted before their reply came home, since the last
    /// [`take_pending_lost`](Self::take_pending_lost). An evicted record settles no race and is never
    /// written off, so its Session's SURBs through a dead relayer may go unnoticed. Zero in a
    /// configuration where `pending` does not fill; non-zero means the byte budget is too small for the
    /// node's outstanding SURBs, and the metric built on it says so.
    pending_lost: Arc<AtomicU64>,
    /// The forward Session packets sent and the Exit's receipts for them, which judge forward relayers; off
    /// unless [`with_forward_receipts`](Self::with_forward_receipts) turns it on.
    forward: Option<Arc<ForwardReceipts>>,
}

impl Default for SurbRoundTripRegistry {
    fn default() -> Self {
        Self::with_budget(MINIMUM_PENDING_SURB_MAX_BYTES)
    }
}

impl std::fmt::Debug for SurbRoundTripRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SurbRoundTripRegistry")
            .field("pairs", &self.inner.len())
            .finish_non_exhaustive()
    }
}

impl SurbRoundTripRegistry {
    /// Report minted and returned SURBs to `observer`. Attach it before cloning this registry.
    pub fn with_observer(mut self, observer: TransportObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Notify the optional observer about minted SURBs independently of graph telemetry drains.
    fn record_minted(&self, paths: ForwardAndReturnPath, count: u64, destination: OffchainPublicKey) {
        self.destinations.insert(paths, destination);
        self.record_expected(paths, count);
        if let Some(observer) = &self.observer {
            observer(TransportEvent::Surb {
                destination,
                paths,
                minted: count,
                returned: 0,
            });
        }
    }

    /// A registry whose pending maps each hold what fits in `max_bytes` of memory, clamped to the range
    /// the config validator accepts, `MINIMUM_PENDING_SURB_MAX_BYTES` to `MAXIMUM_PENDING_SURB_MAX_BYTES`.
    ///
    /// Each map turns the budget into records by the memory one of *its* records costs (see
    /// `record_bytes`), so each honours the budget itself and
    /// the pair, once both fill, uses up to twice it. Clamped rather than trusted so that `0`, or a
    /// record count passed by mistake, can never leave the maps holding next to nothing.
    pub fn with_budget(max_bytes: u64) -> Self {
        let budget = max_bytes.clamp(MINIMUM_PENDING_SURB_MAX_BYTES, MAXIMUM_PENDING_SURB_MAX_BYTES);
        Self::from_maps(RandomEvictionMap::new(budget), RandomEvictionMap::new(budget))
    }

    /// A registry whose pending maps each hold `records` records and evict from the RNG seeded with
    /// `seed`, for tests that need a map small enough to fill and the same eviction every run.
    #[cfg(test)]
    pub(crate) fn with_records(records: usize, seed: u64) -> Self {
        Self::from_maps(
            RandomEvictionMap::with_seed(records, seed),
            RandomEvictionMap::with_seed(records, seed ^ !0),
        )
    }

    fn from_maps(
        pending: RandomEvictionMap<PendingSurb>,
        written_off_legs: RandomEvictionMap<(ReturnRelayers, Instant)>,
    ) -> Self {
        Self {
            inner: Default::default(),
            destinations: Default::default(),
            observer: None,
            pending: Arc::new(pending),
            relayer_health: Default::default(),
            written_off: Default::default(),
            bumped: Default::default(),
            covered_pairs: Default::default(),
            cover_marks: Default::default(),
            covered_ids: Default::default(),
            unsettled_leases: Default::default(),
            leases_of: Default::default(),
            covered_withdrawals: Default::default(),
            pause_events: Default::default(),
            waiting_pairs: Default::default(),
            notice_wait: Duration::ZERO,
            covered_write_offs: Default::default(),
            written_off_legs: Arc::new(written_off_legs),
            write_off_walk: Default::default(),
            pending_lost: Default::default(),
            forward: Default::default(),
        }
    }

    /// Sets how long a dead verdict a counterparty that sends notices can cover is left alone for its notice (see
    /// `write_off`); zero, the default, is no wait. Attach it before cloning, as clones share what it sets.
    pub fn with_notice_wait(mut self, wait: Duration) -> Self {
        // Bounded, so that `Instant + wait` cannot overflow.
        self.notice_wait = wait.min(crate::config::MAX_RETURN_RELAYER_NOTICE_WAIT);
        self
    }

    /// Turns the recording and judging of forward Session packets on or off. Attach it before cloning this
    /// registry, as the clones share what it sets.
    pub fn with_forward_receipts(mut self, enabled: bool) -> Self {
        self.forward = enabled.then(Arc::default);
        self
    }

    /// The forward receipts, which are also the sink the Sessions report them to.
    pub fn forward(&self) -> Option<&Arc<ForwardReceipts>> {
        self.forward.as_ref()
    }

    /// Takes the number of minted SURBs the pending map evicted before their replies could come home
    /// since the last call, because it was full.
    ///
    /// Such a record settles no race and is never written off, and the loss is invisible in every other
    /// counter. Only the pending map is counted: a leg evicted from the written-off map belongs to SURBs
    /// whose accounting a wipe or a write-off already settled, which is no reason to raise the budget.
    /// See [`with_budget`](Self::with_budget).
    pub fn take_pending_lost(&self) -> u64 {
        self.pending_lost.swap(0, Ordering::Relaxed)
    }

    /// Remembers a minted SURB until its reply comes home, and handles the record it evicted when the
    /// map was full: its reply will now find nothing, so it is counted as lost, and the race it was
    /// out on, if its partner's reply was home, can no longer be closed and is discarded.
    ///
    /// An eviction is no evidence about a relayer either way. Left open, the race would expire as a
    /// loss of the relayers on the record's leg, healthy or not, and under sustained eviction that is
    /// enough unanswered races to judge a healthy relayer dead and wipe its Sessions' stock (see
    /// [`open_race_to`](Self::open_race_to) for the eviction that lands before the race opens).
    fn remember(&self, surb_id: HoprSurbId, pending: PendingSurb) {
        if let Some((evicted_id, evicted)) = self.pending.insert(surb_id, pending) {
            self.pending_lost.fetch_add(1, Ordering::Relaxed);
            if evicted.partner_replied.is_some() {
                self.relayer_health.discard_race(&evicted.return_relayers, &evicted_id);
            }
        }
    }

    /// Remembers the leg of a SURB written off or wiped, and discards the race of the leg it evicted:
    /// the reply of that SURB can no longer close it.
    ///
    /// Not counted as lost, see [`take_pending_lost`](Self::take_pending_lost).
    fn remember_written_off(&self, surb_id: HoprSurbId, leg: ReturnRelayers, minted_at: Instant) {
        if let Some((evicted_id, (evicted, _))) = self.written_off_legs.insert(surb_id, (leg, minted_at)) {
            self.relayer_health.discard_race(&evicted, &evicted_id);
            if self.unsettled_leases.load(Ordering::Relaxed) > 0 {
                self.covered_ids.remove(&evicted_id);
            }
        }
    }

    /// Drops the records of either map older than `PENDING_SURB_HORIZON`, a part of each map per call.
    ///
    /// Cheap enough to run inline on every flush tick: it sweeps a sixteenth of the shards, holding one
    /// shard's lock at a time.
    pub fn expire_step(&self) {
        self.pending.expire_step(PENDING_SURB_HORIZON);
        self.written_off_legs.expire_step(PENDING_SURB_HORIZON);
    }

    /// Whether some session has SURBs written off, which is when [`invalid`](Self::invalid) has anything
    /// to report.
    pub fn has_write_offs(&self) -> bool {
        !self.written_off.is_empty()
    }

    /// Whether the reply of the SURB at `pair_index` in its packet says anything about its return path
    /// when it races its partner's: only the SURB the replier spends first does, see
    /// [`FIRST_SPENT_INDEX`].
    ///
    /// The other one is spent after it, so its reply trails the first's by however long the replier
    /// took to get to it, a pause in its reply stream included, and that says nothing about a relayer.
    /// A race therefore opens only in the abnormal order, the later-spent SURB home while the
    /// first-spent one is still out, and what it measures is lateness down to the return path. Judging
    /// both would settle every pair in the normal order, and the largest inter-reply gap the replier
    /// ever had would become the bar a reply must stay out longer than to count as overdue.
    fn judges(&self, pair_index: usize) -> bool {
        pair_index == FIRST_SPENT_INDEX
    }

    /// Opens the race of `partner`, still out over `waiting`, against the reply that just came home over
    /// `home`, and keeps it open only while `partner` can still close it.
    ///
    /// The race is opened after `partner`'s record was updated, so the record can leave the pending map
    /// in between: home, its reply settling a race not yet open, or evicted, its eviction finding no race
    /// to discard. Either way nothing would ever close the race, and it would expire as a loss of the
    /// relayers on `waiting`. Checked after the race is opened, so an eviction after the check finds the
    /// race and discards it itself. A record written off in between is still in `written_off_legs`, and
    /// its race is kept until that SURB's reply comes home and closes it (see
    /// [`SurbTelemetryCodec::on_replied`]), as one written off after the race opened is.
    #[cfg(test)]
    fn open_race(&self, waiting: &ReturnRelayers, partner: HoprSurbId, home: &ReturnRelayers, round_trip: Duration) {
        self.open_race_to(0, waiting, partner, home, round_trip);
    }

    fn open_race_to(
        &self,
        exit_tag: u32,
        waiting: &ReturnRelayers,
        partner: HoprSurbId,
        home: &ReturnRelayers,
        round_trip: Duration,
    ) {
        self.relayer_health
            .open_race_to(exit_tag, waiting, partner, home, round_trip);
        if !self.pending.contains_key(&partner) && !self.written_off_legs.contains_key(&partner) {
            self.relayer_health.discard_race(waiting, &partner);
        }
    }

    fn counters(&self, paths: ForwardAndReturnPath) -> Arc<SurbRoundTripCounters> {
        self.inner.entry(paths).or_default().value().clone()
    }

    /// Records that `count` SURBs were minted over these legs and are expected back.
    pub fn record_expected(&self, paths: ForwardAndReturnPath, count: u64) {
        self.counters(paths).record_expected(count);
    }

    /// The per-relayer health, judged from reply races and published into the graph.
    pub fn relayer_health(&self) -> Arc<RelayerHealth> {
        self.relayer_health.clone()
    }

    /// Ages the write-offs: drops what the counterparty has spent by now (see `WRITE_OFF_HORIZON`), the
    /// write-off of relayers that recovered, and the re-bump marks that ran out. Touches only the small
    /// per-session maps, so it is cheap and runs on every flush.
    pub fn age_write_offs(&self) {
        let health = &self.relayer_health;
        for mut session in self.written_off.iter_mut() {
            session.retain(|relayer, written_off_at| {
                // Spent by the counterparty since, and gone with it: see `WRITE_OFF_HORIZON`.
                while written_off_at
                    .front()
                    .is_some_and(|write_off| write_off.at.elapsed() > WRITE_OFF_HORIZON)
                {
                    written_off_at.pop_front();
                }
                health.is_known_dead(relayer) && !written_off_at.is_empty()
            });
        }
        self.written_off.retain(|_, session| !session.is_empty());
        // A mark stays while its relayer is known dead, its time moved on by every such pass, so that
        // `REBUMP_COOLDOWN` runs from the revival however long the death lasted.
        // A lease is gone once its relayer is revived or dead anew; a verdict reached again is asked about again (the
        // pair stays in `cover_marks`) or, if that finds no notice, written off as inside the cooldown.
        self.covered_pairs
            .retain(|(_, relayer), lease| health.known_dead_since(relayer) == Some(lease.death));
        self.prune_covered_ids();
        // A wait is kept for `REBUMP_COOLDOWN` from the flush that first found the pair ready, also past a revival: a
        // flapping relayer does not restart it.
        self.waiting_pairs.retain(|(_, relayer), first_ready| {
            health.is_known_dead(relayer) || first_ready.elapsed() < REBUMP_COOLDOWN
        });
        let pass = Instant::now();
        self.bumped.retain(|(_, relayer), at| {
            if health.is_known_dead(relayer) {
                *at = pass;
                true
            } else {
                at.elapsed() < REBUMP_COOLDOWN
            }
        });
        self.cover_marks.retain(|pair| self.bumped.contains_key(pair));
    }

    /// The outstanding SURBs whose return path runs through a relayer confirmed dead, in one walk of
    /// the pending map.
    ///
    /// A snapshot, taken shard by shard: SURBs minted, spent or evicted during the walk may or may not
    /// be in it, which `write_off` tolerates by re-checking each before acting.
    /// Empty without a walk when no relayer is confirmed dead.
    ///
    /// The walk is over every record of the map: measured at about 20 ns per record, so some 9 ms at the
    /// 256 MiB default and 20 ms for a million records. It repeats on every flush tick for as long as any relayer is
    /// known dead, which for a relayer that stays dead is for good: probation ends only when a reply comes home
    /// through the relayer. The flush therefore runs it on the blocking pool and only while a relayer is known dead
    /// ([`RelayerHealth::any_known_dead`]), not on a runtime worker.
    pub(crate) fn dead_stock(&self) -> Vec<StockThroughDead> {
        let health = &self.relayer_health;
        // The relayers confirmed dead, once, so that the walk compares against a short list instead of
        // looking each record's relayers up in the health sets.
        let dead: Vec<OffchainPublicKey> = health
            .probation
            .iter()
            .map(|relayer| *relayer)
            .chain(
                health
                    .confirmed
                    .iter()
                    .map(|relayer| *relayer)
                    .filter(|relayer| health.dead.contains(relayer)),
            )
            .collect();
        let mut stock = Vec::new();
        if dead.is_empty() {
            return stock;
        }
        self.pending.for_each(|id, pending| {
            if let Some(relayer) = relayers_of(&pending.return_relayers).find(|relayer| dead.contains(relayer)) {
                stock.push(StockThroughDead {
                    id: *id,
                    pseudonym: pending.pseudonym,
                    dead: relayer,
                    return_relayers: pending.return_relayers,
                    minted_at: pending.minted_at,
                });
            }
        });
        stock
    }

    /// Moves outstanding SURBs whose return path runs through a relayer judged dead, or on probation after
    /// such a verdict, into the per-session write-off, and drops the write-off of relayers that
    /// recovered. This is [`age_write_offs`](Self::age_write_offs), `dead_stock` and
    /// `write_off` in a row; the flush runs them separately, so that the walk is
    /// skipped when no relayer is dead.
    ///
    /// Only the SURBs through the relayer are written off, and only they are counted: the
    /// counterparty's other SURBs are as good as ever until the caller supersedes the whole stock.
    /// A relayer on probation is known dead all the same: the probes the planner's exploration sends
    /// through it are written off like any other SURB through it.
    ///
    /// Returns the sessions a dead verdict reached for the first time, see `write_off`.
    pub fn write_off_dead(&self) -> Vec<HoprPseudonym> {
        self.age_write_offs();
        self.write_off_dead_stock(&|_, _| Cover::Unknown)
    }

    /// Snapshots the stock through dead relayers and writes it off, holding `write_off_walk` throughout.
    ///
    /// `covered` says whether a session's counterparty has the dead relayers covered (see `write_off`).
    fn write_off_dead_stock(
        &self,
        covered: &dyn Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
    ) -> Vec<HoprPseudonym> {
        let _walk = self.write_off_walk.lock();
        self.write_off(self.dead_stock(), covered)
    }

    /// Writes off `stock`, as found by `dead_stock`, and returns the sessions a
    /// dead verdict reached for the first time, i.e. the ones for which a relayer has SURBs outstanding
    /// that were not written off before. The counterparty cannot tell which of the SURBs it holds run
    /// through the dead relayer, since it sees only their first hop, so the caller advances each such
    /// session's SURB generation and the counterparty drops its whole stock on the next push. The
    /// write-off of such a session is dropped at the end of the pass: the wipe takes exactly the SURBs
    /// it counted, and the balancer's reset and paced refill replace them, so counting them on would only
    /// make the balancer produce that many SURBs above the target for good. The SURBs through the relayer
    /// minted after the wipe are written off anew on later passes, and the count stays small and current. The wipe
    /// takes the probes that are out as well, so the relayers waiting on one are probed again (`probes_wiped`).
    ///
    /// A verdict is acted on only once it has held for `VERDICT_CONFIRMATION`: a relayer judged dead in
    /// this flush is written off and bumped at the next one, if it is still dead then. The stock is a
    /// snapshot and a reply may revive its relayer while it is being worked through, so each SURB is
    /// checked against the verdict and the relayer's death again just before it is acted on, and the
    /// death that check reads is the one that tells a probe from stock below. A death found missing
    /// cancels the write-off like a lapsed verdict, even with the verdict still standing: that is a
    /// revival caught half way. Taken for no death at all instead, it would make a revived relayer's
    /// probe stock, and an unreached session's whole generation would be wiped for it.
    ///
    /// Only stock reports a session: a SURB minted through the relayer before it was judged dead, which
    /// the counterparty may hold. One minted after is a probe the planner's exploration sent through a
    /// relayer published at zero or on probation, and is written off without a report. That holds in
    /// a session the wipe never reached too, one opened since or with nothing through the relayer at
    /// the time, which has no mark for the pair: its first probe must not cost it its stock.
    /// A (session, relayer) pair is reported once while the relayer is known dead, and after a reply
    /// revives it once per `REBUMP_COOLDOWN` from the revival: a verdict reached again inside either
    /// is written off as usual but reports nothing.
    ///
    /// # Covered write-off
    ///
    /// The counterparty (the Exit) sets a silent relayer's SURBs aside for a hold and names the relayer in set-aside
    /// notices (`KeepAliveFlag::SettingRelayersAside`): it takes the relayer back inside the hold once it is answering
    /// again, or purges the SURBs when the hold ends and names the relayer to the end of the 45 s window.
    ///
    /// A pair whose counterparty names exactly that relayer (`covered`, see `pairs_covered_now`) is covered: not
    /// reported, and the session's SURB generation is kept. That needs the relayer first on every stock SURB of the
    /// session through it, whatever hop the verdict is about; deeper on any one, the verdict is a bump: the
    /// counterparty sets aside only the SURBs with the relayer first, so the deeper stock would stay in use until used
    /// up (a first-hop verdict does not show that the deeper hop is healthy).
    ///
    /// A covered pair for which a later pass finds a stock SURB with the relayer deeper is not asked again: it is
    /// marked in `bumped` and the SURB is counted as written-off stock. A pair marked by a cover (`cover_marks`)
    /// whose lease went with its death is asked again at a new death inside `REBUMP_COOLDOWN`, like a first
    /// verdict: named, it is covered again with a new lease; capable but not named, it waits once per death;
    /// otherwise it is written off, counted as inside the cooldown, and bumps nothing; with the relayer deeper on
    /// some stock SURB the generation advances. A pair marked by a bump (a withdrawn lease included) keeps the
    /// cooldown in full.
    ///
    /// Of the covered pair's SURBs, those minted a mixing delay or more before `onset` (`COVER_ONSET_SLACK`) move to
    /// `written_off_legs` without being added to `written_off`, since the reported level leaves them out (or will, once
    /// the Exit's hold ends; see `COVER_ONSET_SLACK`). Later ones and probes minted after the verdict are counted as
    /// ever; no probe is wiped.
    ///
    /// **The cover is a lease** (see `check_leases`): final once the relayer was still named `LEASE_FINAL_AFTER` after
    /// its onset; settled at once by a reply through the relayer after the last notice; withdrawn (the session
    /// bumped once) only after notices absent for 9 s, with enough replies on the session's other SURBs and none
    /// through the relayer. A notice is believed for `SET_ASIDE_REPORT_FRESHNESS` (5 s), so a verdict in that time
    /// after the naming stopped is still covered.
    pub(crate) fn write_off(
        &self,
        stock: Vec<StockThroughDead>,
        covered: &dyn Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
    ) -> Vec<HoprPseudonym> {
        let health = &self.relayer_health;
        // A cover the counterparty took back and nothing comes home through is withdrawn: this pass bumps the session.
        let mut reached: Vec<HoprPseudonym> = self.check_leases(covered, Instant::now());
        let (mut covered_now, mut waiting_now) = self.pairs_covered_now(&stock, covered);
        // A session this pass advances loses its whole stock: no cover for it, and its waiting pairs are settled by the
        // advance.
        covered_now.retain(|(session, _), _| !reached.contains(session));
        waiting_now.retain(|(session, _)| !reached.contains(session));
        // Handled as soon as found covered, though no SURB of it may be left to move: a later pass must not take the
        // pair for a new verdict. The confirmation is read again right before the mark: a relayer revived since
        // the snapshot is not handled. The relayer's share of each session's stock, for the lease: its pending
        // SURBs now, before the cover moves any.
        let mut stock_of: HashMap<HoprPseudonym, u64> = HashMap::new();
        if !covered_now.is_empty() {
            let mut sessions: Vec<HoprPseudonym> = covered_now.keys().map(|(session, _)| *session).collect();
            sessions.sort_unstable();
            sessions.dedup();
            self.pending.for_each(|_, pending| {
                if sessions.binary_search(&pending.pseudonym).is_ok() {
                    *stock_of.entry(pending.pseudonym).or_default() += 1;
                }
            });
        }
        let mut through_of: HashMap<(HoprPseudonym, OffchainPublicKey), u64> = HashMap::new();
        // Through the relayer: every SURB with it first, probes included. After a take-back the Exit spends all of
        // them through it, and a reply on a probe revives the relayer, which ends the lease.
        for item in stock
            .iter()
            .filter(|item| is_first_on(&item.return_relayers, &item.dead))
        {
            *through_of.entry((item.pseudonym, item.dead)).or_default() += 1;
        }
        covered_now.retain(|(pseudonym, relayer), named| {
            // The death is read with the confirmation, and a revival since the snapshot takes both away.
            let Some(death) = health
                .known_dead_since(relayer)
                .filter(|_| health.is_confirmed_dead(relayer))
            else {
                return false;
            };
            let now = Instant::now();
            self.cover_marks.insert((*pseudonym, *relayer));
            self.bumped.insert((*pseudonym, *relayer), now);
            self.covered_pairs.insert(
                (*pseudonym, *relayer),
                CoverLease {
                    onset: named.first,
                    last_named: named.last,
                    absent: false,
                    through: through_of.get(&(*pseudonym, *relayer)).copied().unwrap_or(0),
                    stock: stock_of.get(pseudonym).copied().unwrap_or(0),
                    last_home: None,
                    others: 0,
                    others_mark: 0,
                    death,
                    settled: false,
                },
            );
            true
        });
        if !covered_now.is_empty() {
            self.prune_covered_ids();
        }
        let mut covered_written_off: HashMap<(HoprPseudonym, OffchainPublicKey), u64> = HashMap::new();
        for StockThroughDead {
            id,
            pseudonym,
            dead,
            return_relayers,
            minted_at,
        } in stock
        {
            // The death is read once, here, and a missing one cancels the write-off as a lapsed verdict
            // does: a reply that revives the relayer takes out both, one after the other, and a death read
            // later could come back empty for a relayer the verdict was found standing for, which would make
            // a probe look like stock.
            let since = match health.known_dead_since(&dead) {
                Some(since) if health.is_confirmed_dead(&dead) => since,
                // Revived since the snapshot was taken, or being revived now: nothing to write off.
                _ => continue,
            };
            // A covered pair (see `pairs_covered_now`): the SURBs the counterparty holds through the relayer as first
            // relayer are gone from its stock, and from its reported level once its hold ends, so those minted a mixing
            // delay (`COVER_ONSET_SLACK`) or more before `onset` are not added to `written_off` (counting them would
            // take them off `usable = level - written_off count` twice). Later ones are held by the Exit until they
            // come up and are refused, so they are counted, and so is a SURB with the relayer deeper than first found
            // in a later pass. A pair left alone while the notice is awaited keeps its SURBs pending for the next
            // flush; nothing is written off, counted or reported for it.
            if minted_at < since && waiting_now.contains(&(pseudonym, dead)) {
                continue;
            }
            let onset = covered_now
                .get(&(pseudonym, dead))
                .map(|named| named.first)
                .or_else(|| self.covered_pairs.get(&(pseudonym, dead)).map(|lease| lease.onset));
            // A covered SURB's reply must stay attributable to its session for the lease, whatever its accounting.
            if onset.is_some() && minted_at < since && is_first_on(&return_relayers, &dead) {
                self.covered_ids.insert(id, pseudonym);
            }
            if let Some(onset) = onset
                && minted_at < since
                && is_first_on(&return_relayers, &dead)
                && onset
                    .checked_sub(COVER_ONSET_SLACK)
                    .is_none_or(|purged_before| minted_at < purged_before)
            {
                // Out of `pending`, its leg kept for a late reply, and not counted in `written_off` (see the accounting
                // above).
                self.remember_written_off(id, return_relayers, minted_at);
                if self.pending.remove(&id).is_none() {
                    self.written_off_legs.remove(&id);
                    self.covered_ids.remove(&id);
                } else {
                    *covered_written_off.entry((pseudonym, dead)).or_default() += 1;
                }
                continue;
            }
            // Remembered before it leaves `pending`, so that a reply decoded in between finds it in
            // one of the two.
            self.remember_written_off(id, return_relayers, minted_at);
            if self.pending.remove(&id).is_none() {
                // Its reply came home in between and settled it normally: the counterparty no longer
                // holds this SURB, so it is no part of the write-off.
                self.written_off_legs.remove(&id);
                self.covered_ids.remove(&id);
                continue;
            }
            let mut session = self.written_off.entry(pseudonym).or_default();
            let first_for_pair = !session.contains_key(&dead);
            session.entry(dead).or_default().push_back(WriteOff {
                at: Instant::now(),
                minted_at,
            });
            drop(session);
            // A probe, not stock: see the docs above. Judged per SURB, and before the mark, so that a
            // probe written off first leaves the stock SURBs of the same pass free to report the pair.
            if minted_at >= since {
                tracing::trace!(
                    %pseudonym,
                    relayer = %dead,
                    "probe through a relayer known dead, written off without a new SURB generation"
                );
                continue;
            }
            if self.bumped.contains_key(&(pseudonym, dead)) {
                if first_for_pair {
                    tracing::debug!(
                        %pseudonym,
                        relayer = %dead,
                        "SURB through a relayer already bumped for, written off without a new SURB generation"
                    );
                }
                continue;
            }
            self.bumped.insert((pseudonym, dead), Instant::now());
            self.waiting_pairs.remove(&(pseudonym, dead));
            if !reached.contains(&pseudonym) {
                reached.push(pseudonym);
            }
        }
        for ((pseudonym, relayer), named) in &covered_now {
            let again = named.again;
            let written_off = covered_written_off.get(&(*pseudonym, *relayer)).copied().unwrap_or(0);
            self.covered_write_offs.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                %pseudonym,
                %relayer,
                written_off,
                again,
                "dead relayer verdict: the counterparty has set the relayer aside, SURB generation kept"
            );
        }
        // The wipe takes what was counted, whatever else was counted for the session in this pass.
        for pseudonym in &reached {
            self.written_off.remove(pseudonym);
        }
        if !reached.is_empty() {
            // The wipe takes the session's whole stock, so it settles every relayer known dead now,
            // not only the one each pending SURB was found under: a SURB names the first confirmed dead
            // relayer on its path, and one judged in this same flush is not confirmed yet. Left out,
            // such a relayer turns the first SURB through it after the wipe into a pair no wipe has
            // covered, and that SURB is an exploring probe once the relayer is on probation: the
            // generation advanced again for it, and the counterparty dropped a fresh stock of thousands
            // over one SURB. SURBs through these relayers from now on are written off, as through any
            // relayer already bumped for; a relayer that dies after this wipe still gets its own.
            let now = Instant::now();
            let known_dead: Vec<OffchainPublicKey> = health
                .dead
                .iter()
                .map(|relayer| *relayer)
                .chain(health.probation.iter().map(|relayer| *relayer))
                .collect();
            // Its whole stock is taken: every mark of the session is a bump's from now on.
            self.cover_marks.retain(|(session, _)| !reached.contains(session));
            // Its leases go with the stock they covered: a withdrawal must not advance it a second time.
            self.covered_pairs.retain(|(session, _), _| !reached.contains(session));
            self.prune_covered_ids();
            for pseudonym in &reached {
                for relayer in &known_dead {
                    self.bumped.entry((*pseudonym, *relayer)).or_insert(now);
                    self.waiting_pairs.remove(&(*pseudonym, *relayer));
                }
            }

            // The counterparty drops its whole stock on the first batch of the new generation; taking these
            // SURBs out of `pending` keeps a later verdict from counting that stock again.
            // The walk looks every pending record up in the reached sessions: a sorted copy, searched by bisection.
            let mut wiped = reached.clone();
            wiped.sort_unstable();
            wiped.dedup();
            self.write_off_pending_where(|pseudonym, _| wiped.binary_search(pseudonym).is_ok());
            // The probes that were out went with that stock: the relayers waiting on one are probed again.
            health.probes_wiped();
        }
        reached
    }

    /// Whether a pair already marked in `bumped` is asked about again: a cover made the mark, and its lease is gone
    /// because the death it covered ended (see `age_write_offs`).
    fn asked_again(&self, pair: &SessionRelayer) -> bool {
        self.cover_marks.contains(pair) && !self.covered_pairs.contains_key(pair)
    }

    /// The (session, relayer) pairs of `stock` that a dead verdict would reach (for the first time, or asked again) and
    /// that the counterparty has covered, each with the first and the last notice of its streak; and the pairs left
    /// alone this pass while a notice is awaited.
    ///
    /// A pair is asked about only when the relayer is first on every stock SURB of the session through it (on any
    /// leg that holds it, whichever dead relayer the SURB is written off under), whatever hop the verdict is about
    /// (see `write_off`); it qualifies when `covered` names THAT relayer. A session is covered in this pass only if
    /// every pair a verdict reaches for it qualifies or waits.
    ///
    /// A pair marked in `bumped` is skipped unless asked again (see `asked_again`): one then holding the relayer deeper
    /// on some stock SURB makes the session advance: its marks are dropped here when it owns a stock SURB (the
    /// write-off loop then reports the session); one that owns none keeps them, and only the owners' SURBs can report
    /// the session. A pair neither named nor waiting is left out of the result and of the session's decision, and
    /// counted as inside the cooldown.
    ///
    /// A pair not named, whose counterparty has shown it sends notices, waits for [`notice_wait`](Self::notice_wait)
    /// from the flush that first found it ready (an asked-again pair anew at every death): neither covered nor
    /// bumped, its SURBs stay pending. A notice meanwhile covers it; when the wait runs out the session bumps (an
    /// asked-again pair is counted instead). A pair that leaves the stock meanwhile, with no notice and no advance,
    /// sends no `Resume`: the pause ends at its deadline.
    fn pairs_covered_now(
        &self,
        stock: &[StockThroughDead],
        covered: &dyn Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
    ) -> (
        HashMap<SessionRelayer, NamedPair>,
        std::collections::HashSet<SessionRelayer>,
    ) {
        let health = &self.relayer_health;
        // For each pair a verdict would reach: whether the relayer is first on all its stock SURBs, and whether it owns
        // one (the SURB is written off under it).
        let mut reached: HashMap<(HoprPseudonym, OffchainPublicKey), (bool, bool)> = HashMap::new();
        for item in stock {
            // Every confirmed dead relayer on the leg, not only the one the SURB is written off under: a relayer
            // behind another dead one is deeper on this SURB, each judged against its own death.
            for (position, relayer) in relayers_of(&item.return_relayers).enumerate() {
                let since = match health.known_dead_since(&relayer) {
                    Some(since) if health.is_confirmed_dead(&relayer) => since,
                    _ => continue,
                };
                let pair = (item.pseudonym, relayer);
                // A probe, or a pair already handled (an asked-again pair is not): not what this pass reports.
                if item.minted_at >= since || (self.bumped.contains_key(&pair) && !self.asked_again(&pair)) {
                    continue;
                }
                let first = position == 0;
                let owns = relayer == item.dead;
                reached
                    .entry(pair)
                    .and_modify(|(all, owned)| {
                        *all &= first;
                        *owned |= owns;
                    })
                    .or_insert((first, owns));
            }
        }
        let now = Instant::now();
        let mut named: HashMap<SessionRelayer, NamedPair> = HashMap::new();
        let mut waiting: std::collections::HashSet<(HoprPseudonym, OffchainPublicKey)> = Default::default();
        // Per session: whether every pair a verdict reaches for it is covered or waiting.
        let mut sessions: HashMap<HoprPseudonym, bool> = HashMap::new();
        for ((pseudonym, relayer), (all_first, owns)) in &reached {
            let pair = (*pseudonym, *relayer);
            let again = self.asked_again(&pair);
            // An asked-again pair that holds the relayer deeper on some stock SURB does not qualify. If it owns a stock
            // SURB its marks go first, or the write-off loop would read "already bumped for" and report nothing, and
            // the session advances. A pair that owns none keeps them: the loop reaches the session only through the
            // SURBs of the relayers that own them.
            if again && !*all_first {
                if *owns {
                    self.cover_marks.remove(&pair);
                    self.bumped.remove(&pair);
                }
                sessions.insert(*pseudonym, false);
                continue;
            }
            let ok = match if *all_first {
                covered(pseudonym, relayer)
            } else {
                Cover::Unknown
            } {
                Cover::Named { first, last } => {
                    named.insert(pair, NamedPair { first, last, again });
                    true
                }
                Cover::Capable | Cover::Ended { .. } if !self.notice_wait.is_zero() => {
                    // An asked-again pair waits once per death: an entry left by an earlier death is no wait of this
                    // one. A first verdict's entry is kept past a revival: its wait ends in a bump.
                    if again {
                        let since = health.known_dead_since(relayer);
                        let stale = self
                            .waiting_pairs
                            .get(&pair)
                            .is_some_and(|ready| since.is_some_and(|since| *ready < since));
                        if stale {
                            self.waiting_pairs.remove(&pair);
                        }
                    }
                    let mut started = false;
                    let first_ready = *self.waiting_pairs.entry(pair).or_insert_with(|| {
                        started = true;
                        now
                    });
                    let waited = now.saturating_duration_since(first_ready);
                    let waits = waited < self.notice_wait;
                    if started {
                        tracing::debug!(
                            pseudonym = %pseudonym,
                            %relayer,
                            "dead relayer verdict: waiting for the counterparty's set-aside notice"
                        );
                        // The session mints only for distress and a silence while its pair waits (what is minted
                        // meanwhile is wiped if the wait ends in a bump); the last pair of the session settled ends the
                        // pause.
                        self.pause_events.lock().push(PauseEvent::Pause {
                            session: *pseudonym,
                            until: first_ready + self.notice_wait,
                        });
                    }
                    if waits {
                        waiting.insert(pair);
                    } else {
                        tracing::debug!(
                            pseudonym = %pseudonym,
                            %relayer,
                            waited_ms = waited.as_millis() as u64,
                            "dead relayer verdict: no set-aside notice came, the wait is over"
                        );
                    }
                    waits
                }
                Cover::Capable | Cover::Ended { .. } | Cover::Unknown => false,
            };
            // An asked-again pair that is neither named nor waiting is counted as ever and says nothing about its
            // session: it is already marked, so it bumps nothing, and must not make the session's other
            // pairs bump.
            if again && !ok {
                continue;
            }
            sessions.entry(*pseudonym).and_modify(|all| *all &= ok).or_insert(ok);
        }
        // A named pair's wait is over (a bumped pair's is dropped where it is marked).
        for pair in named.keys() {
            // Covered after waiting: the session produces again (a bump ends the pause with the wipe), unless another
            // pair of it still waits: its relayer confirmed dead and `notice_wait` not yet over. An entry
            // kept past a revival is no wait.
            if self.waiting_pairs.remove(pair).is_some()
                && !self.waiting_pairs.iter().any(|other| {
                    other.key().0 == pair.0
                        && health.is_confirmed_dead(&other.key().1)
                        && now.saturating_duration_since(*other.value()) < self.notice_wait
                })
            {
                self.pause_events.lock().push(PauseEvent::Resume { session: pair.0 });
            }
        }
        // A session with a pair that bumps takes nothing of what was found for its other pairs: it is wiped as ever.
        named.retain(|(pseudonym, _), _| sessions.get(pseudonym).copied().unwrap_or(false));
        waiting.retain(|(pseudonym, _)| sessions.get(pseudonym).copied().unwrap_or(false));
        (named, waiting)
    }

    /// Rebuilds what the reply path reads from the covered pairs: the undecided leases (their count and the relayers of
    /// each session), and drops the attribution of covered SURBs of sessions that have none. Run when a lease is
    /// made, decided or dropped.
    fn prune_covered_ids(&self) {
        let mut by_session: HashMap<HoprPseudonym, Vec<OffchainPublicKey>> = HashMap::new();
        for entry in self.covered_pairs.iter() {
            if !entry.value().settled {
                by_session.entry(entry.key().0).or_default().push(entry.key().1);
            }
        }
        let count: usize = by_session.values().map(Vec::len).sum();
        self.leases_of.retain(|session, _| by_session.contains_key(session));
        if count == 0 {
            self.covered_ids.clear();
        } else {
            self.covered_ids.retain(|_, session| by_session.contains_key(session));
        }
        for (session, relayers) in by_session {
            self.leases_of.insert(session, relayers);
        }
        self.unsettled_leases.store(count, Ordering::Relaxed);
    }

    /// A reply came home on a SURB of `pseudonym` whose first relayer is `first`: through that relayer for the
    /// session's undecided lease of it, one more of the session's other replies for its other undecided leases.
    /// Only a load while no lease is undecided.
    fn note_reply_for_covers(&self, pseudonym: &HoprPseudonym, first: Option<&OffchainPublicKey>) {
        if self.unsettled_leases.load(Ordering::Relaxed) == 0 {
            return;
        }
        let Some(relayers) = self.leases_of.get(pseudonym).map(|relayers| relayers.clone()) else {
            return;
        };
        let now = Instant::now();
        for relayer in relayers {
            if let Some(mut lease) = self.covered_pairs.get_mut(&(*pseudonym, relayer)) {
                if lease.settled {
                    continue;
                }
                if first == Some(&relayer) {
                    lease.last_home = Some(now);
                } else {
                    lease.others += 1;
                }
            }
        }
    }

    /// Looks again at every undecided covered pair whose relayer is still confirmed dead, at the start of a pass, at
    /// `now`, and returns the sessions whose cover is withdrawn (the pass bumps them through the normal path,
    /// once).
    ///
    /// The cover is a lease, decided on what the Entry knows of the naming, which lost or sparse notices can make look
    /// like an end:
    /// * **Final** once the relayer was still named `LEASE_FINAL_AFTER` after the lease's onset (the Exit gave it up);
    ///   later notices change nothing. Judged on the onset and the last notice, never on the pass instant or the
    ///   current streak's first notice.
    /// * A reply through the relayer after the last notice **settles** the pair at once. The verdict is not touched
    ///   (only a probe lifts a confirmed verdict, `RelayerHealth::is_fresh_for`).
    /// * A **withdrawal** needs the notices absent for `SET_ASIDE_ABSENCE_DELAY` (9 s) after the last one, and then
    ///   enough replies on the session's other SURBs since the pass that last took in a newer notice, named or first
    ///   read as ended (four through the relayer due at its share of the stock, at least eight) with none through it.
    ///   Replies before that pass are not counted (up to the freshness after the last notice when it read the notice
    ///   named: the relayer's head start, the safe side; longer after a stall, see `see_streak`). A quiet session is
    ///   waited for; the lease is given up without a bump once `WRITE_OFF_HORIZON` has passed since the last notice.
    /// * A streak named again after the notices were absent longer than that delay, the lease undecided (found by a
    ///   pass, or as a first notice that long after the last one the lease saw), is a new set-aside: the onset moves
    ///   and the snapshot of other replies is retaken. Resumed within the delay, it moves nothing.
    /// * No record: as ended, from the last instant the lease saw the relayer named.
    ///
    /// A streak that never breaks keeps its first onset: the cover is final from the first `LEASE_FINAL_AFTER`, a
    /// take-back after that is not looked at, and a cover made again inside it gets the old onset (its new stock,
    /// minted after it, is all counted) and is final at the next pass.
    fn check_leases(
        &self,
        covered: &dyn Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
        now: Instant,
    ) -> Vec<HoprPseudonym> {
        if self.unsettled_leases.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let health = &self.relayer_health;
        // What to look at, collected before anything is asked: the counterparty is queried with no lock of the map
        // held.
        let pairs: Vec<(HoprPseudonym, OffchainPublicKey)> = self
            .covered_pairs
            .iter()
            .filter(|entry| !entry.value().settled && health.is_confirmed_dead(&entry.key().1))
            .map(|entry| *entry.key())
            .collect();
        let mut withdrawn: Vec<(HoprPseudonym, OffchainPublicKey)> = Vec::new();
        let mut decided = false;
        for pair in pairs {
            let (pseudonym, relayer) = &pair;
            let says = covered(pseudonym, relayer);
            let Some(mut lease) = self.covered_pairs.get_mut(&pair) else {
                continue;
            };
            if lease.settled {
                continue;
            }
            let last = match says {
                Cover::Named { first, last } => {
                    lease.see_streak(first, last, &pair);
                    if lease.last_named.saturating_duration_since(lease.onset) >= LEASE_FINAL_AFTER {
                        lease.settled = true;
                        decided = true;
                    }
                    continue;
                }
                Cover::Ended { first, last } => {
                    // A notice newer than the last one the lease saw (no pass while the record read it named) counts
                    // as it does there: the new-set-aside rule, and the replies before this pass are left out.
                    if last > lease.last_named {
                        lease.see_streak(first, last, &pair);
                    }
                    if lease.last_named.saturating_duration_since(lease.onset) >= LEASE_FINAL_AFTER {
                        // Named after the hold could have ended: the relayer was given up, the cover is final.
                        lease.settled = true;
                        decided = true;
                        continue;
                    }
                    last
                }
                // Nothing known: treated as ended, from the last moment the lease saw the relayer named.
                Cover::Capable | Cover::Unknown => lease.last_named,
            };
            if lease.last_home.is_some_and(|home| home > last) {
                tracing::debug!(
                    %pseudonym,
                    %relayer,
                    "the counterparty took the relayer back and replies come home through it: the cover stands"
                );
                lease.settled = true;
                decided = true;
                continue;
            }
            if now.saturating_duration_since(last) < SET_ASIDE_ABSENCE_DELAY {
                // Not absent long enough to read anything into: lost notices decide nothing.
                continue;
            }
            lease.absent = true;
            let others_after = lease.others.saturating_sub(lease.others_mark);
            let through = lease.through.max(1);
            let needed =
                LEASE_MIN_OTHERS.max((LEASE_DUE_THROUGH * lease.stock.saturating_sub(through)).div_ceil(through));
            if others_after >= needed {
                // A revival since the pairs were collected (a probe's reply) ended the death this lease covered:
                // `age_write_offs` drops the lease, with no advance.
                if health.is_confirmed_dead(relayer) && health.known_dead_since(relayer) == Some(lease.death) {
                    withdrawn.push(pair);
                }
            } else if now.saturating_duration_since(last) > WRITE_OFF_HORIZON {
                tracing::debug!(
                    %pseudonym,
                    %relayer,
                    "the counterparty took the relayer back and the session stayed quiet: the lease is given up"
                );
                lease.settled = true;
                decided = true;
            }
        }
        let mut sessions = Vec::new();
        for pair in withdrawn {
            self.covered_pairs.remove(&pair);
            self.bumped.remove(&pair);
            self.cover_marks.remove(&pair);
            self.covered_withdrawals.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                pseudonym = %pair.0,
                relayer = %pair.1,
                "the counterparty took the relayer back and nothing comes home through it, wiping its stock after all"
            );
            if !sessions.contains(&pair.0) {
                sessions.push(pair.0);
            }
        }
        if decided || !sessions.is_empty() {
            self.prune_covered_ids();
        }
        sessions
    }

    /// Writes off `pseudonym`'s pending SURBs minted before `minted_before`, the ones a new SURB generation wipes.
    ///
    /// Walks the whole pending map (some 10 ms at the default budget), so call it off the runtime worker.
    ///
    /// The advance takes the probes that are out along with the rest of the stock, so the relayers waiting on one
    /// are probed again (`probes_wiped`).
    pub fn write_off_pending(&self, pseudonym: &HoprPseudonym, minted_before: Instant) {
        let _walk = self.write_off_walk.lock();
        self.write_off_pending_where(|candidate, minted_at| candidate == pseudonym && minted_at < minted_before);
        // The advance takes the stock the covers were for: a withdrawal must not advance the session again.
        self.cover_marks.retain(|(session, _)| session != pseudonym);
        self.covered_pairs.retain(|(session, _), _| session != pseudonym);
        self.prune_covered_ids();
        // The advance makes the counterparty drop its stock, probes included: the relayers waiting on one are
        // probed again.
        self.relayer_health.probes_wiped();
        // The counterparty drops the old generation's write-offs with the rest of its stock, so, as after a wipe in
        // `write_off`, they no longer count as invalid. Judged by mint time: a walk that raced the advance can have
        // written off an old SURB after the cutoff.
        if let Some(mut session) = self.written_off.get_mut(pseudonym) {
            session.retain(|_, written_off_at| {
                written_off_at.retain(|write_off| write_off.minted_at >= minted_before);
                !written_off_at.is_empty()
            });
        }
        self.written_off.remove_if(pseudonym, |_, session| session.is_empty());
    }

    /// Writes off the pending SURBs of every pseudonym `wiped` accepts, in one walk.
    ///
    /// The legs are kept, so a reply spent in the meantime still proves its relayers alive.
    fn write_off_pending_where(&self, wiped: impl Fn(&HoprPseudonym, Instant) -> bool) {
        let mut doomed: Vec<(HoprSurbId, ReturnRelayers, Instant)> = Vec::new();
        self.pending.for_each(|id, pending| {
            if wiped(&pending.pseudonym, pending.minted_at) {
                doomed.push((*id, pending.return_relayers, pending.minted_at));
            }
        });
        for (id, return_relayers, minted_at) in doomed {
            self.remember_written_off(id, return_relayers, minted_at);
            if self.pending.remove(&id).is_none() {
                // Spent in between: the counterparty no longer holds it.
                self.written_off_legs.remove(&id);
            }
        }
    }

    /// Per session, how many SURBs held by the counterparty cannot bring a reply home, and their share
    /// of all it was handed that are still accounted for.
    ///
    /// Walks the whole pending map to count what is outstanding per session, as does
    /// `dead_stock`. Called only while some session has written-off SURBs
    /// ([`has_write_offs`](Self::has_write_offs)), which lasts as long as a relayer stays dead and
    /// SURBs keep being minted through it, so on every flush tick for a permanently dead one. At the
    /// 256 MiB default the walk takes some 10 ms (see `dead_stock`), so the flush runs it on the
    /// blocking pool, not on a runtime worker and not on the packet hot path.
    pub fn invalid(&self) -> HashMap<HoprPseudonym, (u64, f64)> {
        if self.written_off.is_empty() {
            return HashMap::new();
        }
        let mut outstanding: HashMap<HoprPseudonym, u64> = HashMap::new();
        self.pending.for_each(|_, pending| {
            *outstanding.entry(pending.pseudonym).or_default() += 1;
        });
        self.written_off
            .iter()
            .map(|session| {
                let count: u64 = session.values().map(|written_off_at| written_off_at.len() as u64).sum();
                let total = count + outstanding.get(session.key()).copied().unwrap_or_default();
                (*session.key(), (count, count as f64 / total.max(1) as f64))
            })
            .collect()
    }

    /// Drops the write-off and the re-bump cooldown of a session that no longer exists.
    pub fn forget_session(&self, pseudonym: &HoprPseudonym) {
        self.written_off.remove(pseudonym);
        self.bumped.retain(|(session, _), _| session != pseudonym);
        self.cover_marks.retain(|(session, _)| session != pseudonym);
        self.covered_pairs.retain(|(session, _), _| session != pseudonym);
        self.prune_covered_ids();
        self.waiting_pairs.retain(|(session, _), _| session != pseudonym);
    }

    /// The covered write-offs: (session, relayer) pairs whose session's SURB generation was kept because the
    /// counterparty had the dead relayer set aside, since the last call.
    pub fn take_covered_write_offs(&self) -> u64 {
        self.covered_write_offs.swap(0, Ordering::Relaxed)
    }

    /// The (session, relayer) pairs whose cover lease was withdrawn (the counterparty took the relayer back and nothing
    /// came home through it) since the last call: decisions, per pair. The flush advances each such session once,
    /// unless it has closed.
    pub fn take_covered_withdrawals(&self) -> u64 {
        self.covered_withdrawals.swap(0, Ordering::Relaxed)
    }

    /// The changes of sessions' production the last passes asked for, oldest first. The transport applies them: `Pause`
    /// pauses the session's SURB production (see `pause_production_until`) until the instant, `Resume` ends the pause;
    /// a wipe of the session's stock ends it too, without an event.
    pub fn take_pause_events(&self) -> Vec<PauseEvent> {
        std::mem::take(&mut *self.pause_events.lock())
    }

    /// Records that `count` replies arrived over these legs.
    pub fn record_observed(&self, paths: ForwardAndReturnPath, count: u64) {
        self.counters(paths).record_observed(count);
        if let Some(observer) = &self.observer {
            let destination = self.destinations.get(&paths).map(|destination| *destination);
            if let Some(destination) = destination {
                observer(TransportEvent::Surb {
                    destination,
                    paths,
                    minted: 0,
                    returned: count,
                });
            }
        }
    }

    /// Takes every non-empty entry, resetting the counts.
    pub fn drain(&self) -> Vec<(ForwardAndReturnPath, u64, u64)> {
        self.inner
            .iter()
            .filter_map(|entry| {
                let (expected, observed) = entry.value().take();
                (expected > 0 || observed > 0).then(|| (*entry.key(), expected, observed))
            })
            .collect()
    }
}

/// Resolves a node to the slot it occupies in a [`PathId`].
///
/// Taken as a function rather than as a graph so the codec decorator stays free of the graph's type
/// parameters -- the packet pipeline builder is already deeply generic and has no graph handle of
/// its own to thread through.
pub type PathSlotResolver = Arc<dyn Fn(&OffchainPublicKey) -> Option<u64> + Send + Sync>;

/// A resolver that places no node, so nothing is ever attributed.
///
/// Lets the decorator be installed unconditionally: with no graph to resolve against, every leg
/// fails to build an id and is skipped before it reaches the pending map.
pub fn no_path_slots() -> PathSlotResolver {
    Arc::new(|_| None)
}

/// The relayers of a reply leg, from the first after the replier to the last before us.
pub(crate) type ReturnRelayers = [Option<OffchainPublicKey>; PATH_ID_SLOTS];

/// A fingerprint of an Exit, `0` reserved for an unknown one: it keeps what is stored per SURB small.
fn exit_tag(exit: &OffchainPublicKey) -> u32 {
    let bytes: &[u8] = exit.as_ref();
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).max(1)
}

/// What a minted SURB is remembered by until its reply comes home.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingSurb {
    /// The Exit it was minted for, see [`exit_tag`]; `0` if unknown.
    exit_tag: u32,
    /// Legs the round-trip traverses, for the counts and graph attribution.
    paths: ForwardAndReturnPath,
    /// The session it was minted for.
    pseudonym: HoprPseudonym,
    /// Relayers the reply passes, any of which a late or missing reply implicates.
    return_relayers: ReturnRelayers,
    /// When this SURB and its partner were minted; both round-trips run from here.
    minted_at: Instant,
    /// The SURB minted in the same packet over another return path, which this one races.
    partner: Option<HoprSurbId>,
    /// Its position in the pair, `0` or `1`; see [`SurbRoundTripRegistry::judges`].
    pair_index: usize,
    /// The partner's relayers and when its reply came home, once it has.
    partner_replied: Option<(ReturnRelayers, Instant)>,
}

/// An outstanding SURB whose return path runs through a relayer confirmed dead, as found by
/// [`SurbRoundTripRegistry::dead_stock`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct StockThroughDead {
    id: HoprSurbId,
    pseudonym: HoprPseudonym,
    /// The first relayer on its return path that was confirmed dead.
    dead: OffchainPublicKey,
    return_relayers: ReturnRelayers,
    minted_at: Instant,
}

/// Per-relayer health from reply races: two SURBs of one packet share mint time, forward path and
/// store slot, so the gap between their replies is down to the return paths alone.
#[derive(Debug, Default)]
pub struct RelayerHealth {
    relayers: DashMap<OffchainPublicKey, RaceHistory>,
    /// Neighbours we lost our own connection to, to re-plan when one comes or goes.
    lost_neighbours: DashSet<OffchainPublicKey>,
    neighbours_changed: AtomicBool,
    /// Relayers judged dead: black holes as of the last flush, published at `0`.
    dead: DashSet<OffchainPublicKey>,
    /// When each relayer in `dead` was judged, for `VERDICT_CONFIRMATION`. Removed with the relayer.
    dead_since: DashMap<OffchainPublicKey, Instant>,
    /// Relayers in `dead` whose verdict held for `VERDICT_CONFIRMATION`, and so is acted on. A verdict
    /// that lapses before it is confirmed is withdrawn rather than put on probation: it never held.
    confirmed: DashSet<OffchainPublicKey>,
    /// Relayers whose dead verdict has lapsed without a reply that is news about them coming home through them,
    /// published at `PROBATION_HEALTH` until a probe is out through them (`probed`), when the next flush puts them
    /// back to dead for their `probe_wait`. Disjoint from `dead`; a relayer leaves both only by such a reply (see
    /// `RelayerHealth::is_fresh_for`).
    probation: DashSet<OffchainPublicKey>,
    /// Relayers on probation that SURBs have been minted through since their verdict lapsed, and how many:
    /// their probe is out, and the next flush takes them off probation (see `refresh`). Forgotten when a SURB
    /// generation is advanced, which takes the probe with it (`probes_wiped`).
    probed: DashMap<OffchainPublicKey, u32>,
    /// For a relayer whose probe went out: until when it stays dead before the next probation. Removed when a
    /// reply revives it. A SURB generation advanced while the wait runs ends it (`probes_wiped`).
    probe_wait: DashMap<OffchainPublicKey, Instant>,
    /// Whether any relayer is on probation, for the mint path, which asks for every minted SURB.
    any_on_probation: AtomicBool,
    /// When each relayer known dead was first judged dead in its current death, kept through probation
    /// and any later verdict until a reply revives it. A SURB minted through it after that is a probe the
    /// planner's exploration sent, not stock the counterparty held when it died; see
    /// [`SurbRoundTripRegistry::write_off_dead`].
    known_dead_since: DashMap<OffchainPublicKey, Instant>,
    /// For a relayer judged dead while it still delivered over its other hop, the hop its verdict is
    /// about: only a reply over that one lifts it (see [`Self::revive_by_reply`]). None for a relayer
    /// that delivered nothing at all, which any reply through it revives. Kept from the verdict through
    /// probation, removed with the death.
    dead_over: DashMap<OffchainPublicKey, Hop>,
    /// Relayers that would be judged over one of their hops while delivering over the other, and since
    /// when: suspected, with nothing published or written off for them yet (see [`Self::has_stood`]). The
    /// hop is the one they are suspected over: a suspicion over the other hop is a new one.
    suspected: DashMap<OffchainPublicKey, (Hop, Instant)>,
    /// Health last handed to the graph, below `1.0` only.
    published: DashMap<OffchainPublicKey, f64>,
    /// The (exit, relayer) pairs with an active forward verdict, set by the flush: one overdue reply from that Exit
    /// makes the relayer a suspect.
    forward_judged: parking_lot::RwLock<std::collections::HashSet<(u32, OffchainPublicKey)>>,
    /// When a reply last came home, through any relayer, for any session.
    last_reply: LastReply,
}

/// When a reply last came home, kept in atomics: it is recorded for every reply, on the packet hot path.
///
/// Milliseconds since an epoch fixed at construction, plus one, so that `0` is "none yet".
#[derive(Debug)]
struct LastReply {
    epoch: Instant,
    since_epoch_ms_plus_one: AtomicU64,
}

impl Default for LastReply {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            since_epoch_ms_plus_one: AtomicU64::new(0),
        }
    }
}

/// The position, in a pair of SURBs minted together, of the one the replier spends first: the first,
/// as a replier spends its SURBs oldest first (FIFO is the only pop order, see
/// `hopr_protocol_hopr::SurbPopOrder`).
///
/// Only that SURB's lateness is down to its return path. The other is spent right after it, so it
/// trails the first-spent one by the replier's pace rather than by a relayer's fault. A race opens
/// only when the later-spent SURB is home while the first-spent one is still out.
///
/// Share-first tiers can separate a pair even so: a SURB carrying a PIX share is spent before
/// share-less ones, whatever their ages. See [`SurbRoundTripRegistry::judges`].
const FIRST_SPENT_INDEX: usize = 0;

/// One race as one of its relayers saw it.
#[derive(Debug, Clone, Copy)]
struct Race {
    at: Instant,
    /// Seconds this relayer finished after its partner, negative when before.
    margin: f64,
    /// Seconds the faster of the two replies took to come home.
    winning_round_trip: f64,
}

impl Race {
    /// Its reply never came home within the time a SURB is remembered.
    fn lost(&self) -> bool {
        self.margin >= PENDING_SURB_TTL.as_secs_f64()
    }
}

#[derive(Debug, Default)]
struct RaceHistory {
    races: VecDeque<Race>,
    /// Races whose partner is home while this relayer's reply is not, by the SURB still out. Each
    /// counts as lost by at least the time since the partner came home.
    open: HashMap<HoprSurbId, Race>,
    /// The leg each of those replies is out on, and this relayer's position on it. Beside `open` and
    /// not in it: a race is the same race over any leg, the leg only decides how long the reply is
    /// given and which reply answers it (see [`unanswered`](Self::unanswered)).
    open_legs: HashMap<HoprSurbId, (ReturnRelayers, usize)>,
    /// The Exit each of those replies is out from, where it is known.
    open_exits: HashMap<HoprSurbId, u32>,
    /// How far back its races count, set when it is judged; zero until then.
    memory: Duration,
    /// When a reply last came home through this relayer over each of its two hops, whether or not it
    /// settled a race.
    /// Forgotten after [`PENDING_SURB_TTL`], when no open race is old enough for it to matter.
    last_home: HashMap<Hop, Instant>,
}

/// The fewest races whose median no single race decides.
pub(crate) const MIN_RACES: usize = 3;

/// The fewest overdue replies that make a relayer a black hole over one of its hops while it delivers
/// over the other (see [`RaceHistory::hop_at_fault`]).
///
/// More than [`MIN_RACES`]. That it delivers at all says it is alive, so what is left to judge is
/// one hop, on half its replies, and a verdict over one hop is acted on once that hop has been
/// silent for a flush, which a hop carrying little is anyway. With replies lost at random,
/// [`MIN_RACES`] in a row over one hop then come about by chance. Simulated on this code with every
/// relayer healthy and 5 or 10 % of the replies lost: with return paths drawn at random among 30
/// relayers, 13 verdicts acted on with three against 3 with four; with the planner's sets of eight
/// paths it makes no difference (5 against 4). It is margin, and cheap: on a cluster a relayer cut
/// off from the replier has a median of 9 replies overdue at the flush that first suspects it.
const MIN_RACES_OVER_ONE_HOP: usize = 4;

impl RaceHistory {
    fn forget_older_than(&mut self, memory: Duration) {
        while self.races.len() > MIN_RACES && self.races.front().is_some_and(|race| race.at.elapsed() > memory) {
            self.races.pop_front();
        }
    }

    /// The races that settled, as opposed to those that expired open and were booked as lost.
    fn finished(&self) -> impl Iterator<Item = &Race> {
        self.races.iter().filter(|race| !race.lost())
    }

    /// The bar this relayer's replies are held to: how late one usually is (see
    /// [`usual_margin`](Self::usual_margin)), or, while it has settled too few races for that,
    /// `fallback_usual` raised to whatever its own settled races measure. `None` while neither exists.
    fn bar(&self, fallback_usual: Option<f64>) -> Option<f64> {
        // No round-trip floor: a round trip includes the time the SURB waited in the replier's store,
        // seconds to a minute after a drain, while both SURBs of a pair wait alike, so margins don't.
        match (self.usual_margin(), fallback_usual) {
            (Some(usual), _) => Some(usual),
            (None, Some(fallback)) => Some(
                self.finished()
                    .map(|race| race.margin.abs())
                    .fold(0.0, f64::max)
                    .max(fallback),
            ),
            (None, None) => None,
        }
    }

    /// How late a reply of this relayer usually is: the largest margin of its settled races, or `None`
    /// until it has settled [`MIN_RACES`] of them, too few for the figure to mean anything.
    fn usual_margin(&self) -> Option<f64> {
        (self.finished().count() >= MIN_RACES)
            .then(|| self.finished().map(|race| race.margin.abs()).fold(0.0, f64::max))
    }

    /// The replies through it that are out for longer than its bar, with nothing home through it, over
    /// the hop each of them is out on, since it fell due. At least [`MIN_RACES`] of them that nothing has
    /// come home after over either hop make it a black hole (see [`unanswered_at_all`](Self::unanswered_at_all)),
    /// and [`MIN_RACES_OVER_ONE_HOP`] over one hop while it delivers over the other make it one over that
    /// hop (see [`hop_at_fault`](Self::hop_at_fault)). The bar is the largest margin of the races it
    /// finished, or, while it has finished too few, the borrowed one below.
    ///
    /// A reply is overdue only if a reply came home, through any relayer, after its grace ran out
    /// (`last_reply`): the network was delivering while this relayer was not. Without that, nothing
    /// tells a dead relayer from a pause. The replier's stream stops for a settle, a phase change or
    /// idle, nothing is home for anybody during it, and a few replies lost at random before it would
    /// pass for a verdict, each costing the session its whole stock. An outage of every return
    /// relayer is likewise no verdict on any one of them. When the stream resumes an alive relayer
    /// settles a race, which clears the condition below, while a dead one never does.
    ///
    /// A relayer that has settled fewer than [`MIN_RACES`] races has no margin of its own to go by,
    /// and races settle only in the abnormal order, so a clean history is common. It borrows
    /// `fallback_usual`, the bar of the best-measured relayer, raised to whatever its own settled races
    /// measure (`own.max(fallback)`), and is not judged at all while no relayer has one. "Home through
    /// it" is any reply over a leg it is on that reached it over the same hop as the overdue one would
    /// (see [`Hop`]): from the replier when it is first on both legs, from another relayer when it is
    /// not. The same hop, because that is what the overdue reply says something about. A relayer cut off
    /// from the replier goes on delivering behind other relayers, and counting those replies kept it from
    /// ever being a suspect: measured with that link cut, the relayer behind it on those legs was judged
    /// in its place and stayed out for 90 s, or nobody was and the replier spent a quarter of its replies
    /// into the cut for as long as its stock lasted. The relayer's own races that expired open and were
    /// booked as lost are not replies that came home, and must not reset the clock.
    ///
    /// A reply is held to the bar of the slowest relayer on its leg, `bars` having every relayer's: it
    /// can be no earlier than that relayer lets it be, whichever of them is asked. Held to its own bar,
    /// a relayer behind a slower one had replies overdue that the slower one did not, and was the only
    /// suspect. Measured on a cluster behind a relayer stalling for seconds: three such replies, the
    /// relayer judged in the stalling one's place and out for 80 s, the stock wiped twice.
    ///
    /// Each overdue race is judged on its own: one that a reply through the relayer came home after is
    /// answered, the relayer was delivering after the reply it lost, which was then lost at random.
    /// Comparing the latest reply with the *oldest* overdue race instead lets one stale race, or the
    /// replies already past the relayer when it died, hold a verdict back until that race expires, up
    /// to a minute.
    ///
    /// Returns those replies, by SURB and with when each fell due, empty while the relayer cannot be
    /// judged at all; whether they make it a black hole is up to [`explain_away`], which sets aside the
    /// ones a relayer already judged dead explains.
    fn unanswered(
        &self,
        last_reply: Option<Instant>,
        fallback_usual: Option<f64>,
        bars: &HashMap<OffchainPublicKey, f64>,
    ) -> Vec<(HoprSurbId, Instant)> {
        let Some(own) = self.bar(fallback_usual) else {
            return Vec::new();
        };
        let now = Instant::now();
        self.open
            .iter()
            .filter_map(|(surb, race)| {
                // The bar of the slowest relayer on the reply's leg (see above).
                let bar = self
                    .open_legs
                    .get(surb)
                    .into_iter()
                    .flat_map(|(leg, _)| relayers_of(leg))
                    .filter_map(|relayer| bars.get(&relayer))
                    .fold(own, |bar, other| bar.max(*other));
                race.at
                    .checked_add(Duration::from_secs_f64(bar))
                    .map(|due| (*surb, due))
            })
            // Due, and overdue while others delivered (see above)...
            .filter(|(_, due)| *due < now && last_reply.is_some_and(|reply| reply > *due))
            // ...and nothing home through it over the same hop since it fell due.
            .filter(|(surb, due)| self.home_over_the_hop_of(surb).is_none_or(|home| home < *due))
            .collect()
    }

    /// Of the replies `unanswered` over the hop they are out on, those that nothing has come home after
    /// through this relayer over either hop: what it is judged on as a whole.
    ///
    /// Any reply through it answers them, as before its hops were told apart, and not only one over
    /// the same hop. Counting what is unanswered over each hop and adding the two up judged a
    /// relayer for a reply lost here and two lost there while it delivered over both: simulated as
    /// for [`Hop`], 13 wipes with the two added up against 4 this way, and 2 with the hops not told
    /// apart at all.
    fn unanswered_at_all(&self, unanswered: &[(HoprSurbId, Instant)]) -> Vec<HoprSurbId> {
        let home = self.last_home.values().max().copied();
        unanswered
            .iter()
            .filter(|(_, due)| home.is_none_or(|home| home < *due))
            .map(|(surb, _)| *surb)
            .collect()
    }

    /// The hop the replies `unanswered` are out on, if they are all out on the same one and the relayer
    /// has delivered over the other since the oldest of them opened. Its verdict is then about that hop
    /// and not about the relayer as a whole: the replier can no longer reach it, say, while other
    /// relayers still can.
    fn hop_at_fault(&self, unanswered: &[(HoprSurbId, Instant)]) -> Option<Hop> {
        let mut hops = unanswered.iter().filter_map(|(surb, _)| self.hop_of(surb));
        let hop = hops.next()?;
        if hops.any(|other| other != hop) {
            return None;
        }
        let oldest = unanswered
            .iter()
            .filter_map(|(surb, _)| self.open.get(surb))
            .map(|race| race.at)
            .min()?;
        self.last_home
            .iter()
            .any(|(other, home)| *other != hop && *home >= oldest)
            .then_some(hop)
    }

    /// When a reply last came home through this relayer over the hop the open race of `surb` waits on.
    ///
    /// Any reply over that hop counts, in the normal order too: it settles no race, but it is the
    /// relayer delivering all the same.
    fn home_over_the_hop_of(&self, surb: &HoprSurbId) -> Option<Instant> {
        self.hop_of(surb).and_then(|hop| self.last_home.get(&hop)).copied()
    }

    /// The hop the open race of `surb` waits on.
    fn hop_of(&self, surb: &HoprSurbId) -> Option<Hop> {
        self.open_legs.get(surb).map(|(_, position)| Hop::at(*position))
    }
}

/// A relayer whose overdue replies would make it a black hole.
#[derive(Debug)]
pub(crate) struct Suspect<K> {
    pub(crate) relayer: K,
    /// Its unanswered replies.
    pub(crate) unanswered: Vec<HoprSurbId>,
    /// Every reply still out on a leg through it, with the relayer's position on that leg: those it
    /// holds a race on, and those unanswered for another suspect (see [`Suspect::note_legs`]).
    pub(crate) open: HashMap<HoprSurbId, usize>,
    /// How many of its unanswered replies must be left unexplained for it to be a black hole:
    /// [`MIN_RACES`], or [`MIN_RACES_OVER_ONE_HOP`] for one that delivers over its other hop.
    pub(crate) needed: usize,
}

impl Suspect<OffchainPublicKey> {
    /// Adds the replies of `legs`, unanswered for some suspect, whose leg this relayer is on without
    /// holding a race on them. It holds none where it is on the partner's leg over the same hop, yet the
    /// reply went through it all the same, and a relayer that stalls passes one reply of a pair and
    /// holds the other.
    fn note_legs(&mut self, legs: &HashMap<HoprSurbId, ReturnRelayers>) {
        for (surb, leg) in legs {
            let on_the_leg =
                hops_of(leg).find_map(|(relayer, _, position)| (relayer == self.relayer).then_some(position));
            if let Some(position) = on_the_leg {
                self.open.entry(*surb).or_insert(position);
            }
        }
    }
}

impl<K: Copy + Eq + std::hash::Hash + std::fmt::Display> Suspect<K> {
    /// How many of the replies `unanswered_for_any` suspect are out on a leg through this one, and how
    /// far down those legs it sits (its positions on them, summed).
    fn explains(&self, unanswered_for_any: &std::collections::HashSet<HoprSurbId>) -> (usize, usize) {
        self.open
            .iter()
            .filter(|(surb, _)| unanswered_for_any.contains(*surb))
            .fold((0, 0), |(explains, depth), (_, position)| {
                (explains + 1, depth + position)
            })
    }

    /// Whether the overdue replies do not tell this suspect from `other`: each explains as many, each
    /// is on the leg of every reply the other has unanswered, and this one is not ahead of the other
    /// on all the legs they share.
    fn is_tied_with(&self, other: &Self, unanswered_for_any: &std::collections::HashSet<HoprSurbId>) -> bool {
        self.explains(unanswered_for_any).0 == other.explains(unanswered_for_any).0
            && self.unanswered.iter().all(|surb| other.open.contains_key(surb))
            && other.unanswered.iter().all(|surb| self.open.contains_key(surb))
            && !self
                .open
                .iter()
                .filter(|(surb, _)| unanswered_for_any.contains(*surb))
                .filter_map(|(surb, position)| other.open.get(surb).map(|behind| (position, behind)))
                .all(|(position, behind)| position < behind)
    }
}

/// Of the relayers whose overdue replies would make them black holes, those whose lateness no other
/// one explains.
///
/// A reply out late counts against every relayer on its leg that its partner's leg does not share,
/// since a race cannot tell which of them held it. With a leg's relayers drawn from many, the
/// relayers on legs through a dead one collected its overdue replies too, and were judged dead with
/// it: on a cluster, an innocent relayer was judged dead in two of every three runs that killed one
/// (48 of 72) once the paths were spread over every first relayer, against one in four before.
///
/// A dead relayer is on all the legs that failed through it, an innocent one only on those it
/// shares with it, so the dead one explains the most: the most replies, unanswered for any suspect,
/// that are out on a leg through it. They are taken in that order: one is a black hole if at least
/// [`MIN_RACES`] of its unanswered replies ([`MIN_RACES_OVER_ONE_HOP`] for one that delivers over its other
/// hop) are on legs through no relayer already taken, and every
/// reply out on a leg through it is then explained. Two relayers dead at once are both taken while
/// each has replies the other does not explain; one that only ever sat on legs through the other
/// cannot be told from an innocent one, and waits until those legs are gone.
///
/// What a suspect explains, and not how many replies it has unanswered itself: each relayer counts
/// those by its own bar, so of two relayers on the same legs the one with the shorter bar has more of
/// them, whichever of the two lost them. Measured with the replier's link to a relayer cut: the relayer
/// behind it on those legs, with a bar of 0.22 s against 0.38 s, had 4 unanswered replies to its 2 and
/// then 12 to its 11, was taken first and confirmed, which cost two wipes of the stock and kept a
/// healthy relayer out for the rest of the session.
///
/// The fewest relayers that explain the overdue replies are taken, so the reverse also holds: a live
/// relayer whose every leg ran through relayers that died collects all their overdue replies, more
/// than any of them has, and is taken in their place, one dead relayer explaining the lateness as well
/// as two. That takes a live relayer with nothing delivered through it since: one that also sits on a
/// leg that delivers has its overdue replies answered (see [`RaceHistory::unanswered`]) and is no
/// suspect.
///
/// A suspect explains a reply by being on its leg, whether or not it holds a race on it itself. A
/// relayer on both legs of a pair over the same hop holds none (see [`RelayerHealth::open_race_to`]), and
/// one that stalls is exactly that: it passes one reply and holds the other. Measured on a cluster,
/// counting only the races held: the relayer behind a stalling one had 20 replies unanswered, at least
/// three of them on legs where the stalling one held no race, so the stalling one did not explain them
/// and the healthy one was judged, wiped for and kept out for 80 s, with the stalling one on every one
/// of those legs.
///
/// Relayers that explain equally many are taken from the one further up the legs of those replies: a
/// dead relayer and one that only ever follows it explain the same replies, and what the upstream one
/// loses never reaches the other.
///
/// Two that explain the same replies with neither ahead of the other on all their legs are a tie the
/// evidence does not decide, and neither is taken at this flush: their replies count as explained, so
/// that nobody else is judged for them, and the next reply out on a leg through one alone decides.
/// Taking one of them is a guess. Measured on a cluster, with the tie going to the smaller summed
/// position: 5 such ties in 64 runs, the dead relayer taken in 2 and a healthy one in 3, each of those
/// costing a wipe of the stock for nothing and a second one two to four seconds later. A relayer
/// `known_dead` already is never set aside this way: its verdict stands, and explains the other's.
pub(crate) fn explain_away<K: Copy + Eq + std::hash::Hash + std::fmt::Display>(
    mut suspects: Vec<Suspect<K>>,
    known_dead: impl Fn(&K) -> bool,
) -> std::collections::HashSet<K> {
    let unanswered_for_any: std::collections::HashSet<HoprSurbId> = suspects
        .iter()
        .flat_map(|suspect| suspect.unanswered.iter().copied())
        .collect();
    suspects.sort_by_cached_key(|suspect| {
        let (explains, depth) = suspect.explains(&unanswered_for_any);
        (std::cmp::Reverse(explains), depth, suspect.relayer.to_string())
    });
    let mut explained: std::collections::HashSet<HoprSurbId> = std::collections::HashSet::new();
    let mut black_holes = std::collections::HashSet::new();
    let mut set_aside = std::collections::HashSet::new();
    for (rank, suspect) in suspects.iter().enumerate() {
        let relayer = suspect.relayer;
        if set_aside.contains(&relayer) {
            continue;
        }
        let own = suspect
            .unanswered
            .iter()
            .filter(|surb| !explained.contains(*surb))
            .count();
        if own < suspect.needed {
            tracing::debug!(
                %relayer,
                unanswered = suspect.unanswered.len(),
                own,
                "overdue replies explained by a relayer judged dead on their legs"
            );
            continue;
        }
        let tied = suspects[rank + 1..]
            .iter()
            .filter(|_| !known_dead(&relayer))
            .find(|other| !set_aside.contains(&other.relayer) && suspect.is_tied_with(other, &unanswered_for_any));
        let Some(other) = tied else {
            black_holes.insert(relayer);
            explained.extend(suspect.open.keys().copied());
            continue;
        };
        set_aside.insert(other.relayer);
        explained.extend(suspect.open.keys().chain(other.open.keys()).copied());
        if known_dead(&other.relayer) {
            black_holes.insert(other.relayer);
        } else {
            tracing::debug!(%relayer, other = %other.relayer, "overdue replies do not tell two relayers apart yet");
        }
    }
    black_holes
}

/// A relayer's standing in its races: median margin behind its partners, that median's
/// uncertainty, and the fastest round-trip among them.
#[derive(Debug, Clone, Copy)]
struct Judgement {
    margin: f64,
    uncertainty: f64,
    fastest: f64,
}

impl Judgement {
    /// Health from the relayer's lateness, `unit` being the fastest round-trip any relayer made:
    /// lagging by less than that costs nothing.
    fn health(&self, unit: f64) -> f64 {
        unit / unit.max(self.margin - self.uncertainty)
    }

    /// The healths its races cannot tell apart: lateness within its uncertainty, or within a
    /// round-trip, which healthy relayers differ by anyway.
    fn indistinct(&self, unit: f64) -> std::ops::RangeInclusive<f64> {
        let slack = self.uncertainty.max(unit);
        unit / unit.max(self.margin + slack)..=unit / unit.max(self.margin - slack)
    }
}

/// Whether `relayer` is the first relayer after the replier on `leg`: position 0, the hop a counterparty setting
/// first return relayers aside acts on.
fn is_first_on(leg: &ReturnRelayers, relayer: &OffchainPublicKey) -> bool {
    relayers_of(leg).next().as_ref() == Some(relayer)
}

fn relayers_of(leg: &ReturnRelayers) -> impl Iterator<Item = OffchainPublicKey> + '_ {
    leg.iter().flatten().copied()
}

/// Where a reply reaches a relayer from on its return leg: the replier, when the relayer is the leg's
/// first, or another relayer.
///
/// Two hops, and not one for every relayer that can come before it. The replies through a relayer
/// are evidence about it only as far as other replies answer them (see
/// [`RaceHistory::unanswered`]). Told apart by the relayer before it, they are split over as many
/// hops as there are relayers: a reply lost at random then stays unanswered until the next one
/// comes over the very same hop, and three of those, anywhere among its hops, are a verdict.
/// Simulated on this code with every relayer healthy, 5 or 10 % of the replies lost at random and
/// return paths taken from sets of eight that are redrawn every five seconds, as the planner keeps
/// them (7 and 30 relayers, two and three hops, 20 and 130 replies a second, 5.3 hours in all):
/// with a hop per relayer before it the stock was wiped for a healthy relayer 124 times, with these
/// two hops 4 times, and twice where any reply through a relayer answers. A cluster of 7 relayers,
/// whose planner keeps drawing the same few paths, shows none of it: no wipe in 30 minutes at 10 %
/// loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Hop {
    FromReplier,
    FromRelayer,
}

impl Hop {
    /// The hop of the relayer at `position` on a leg.
    fn at(position: usize) -> Self {
        if position == 0 {
            Self::FromReplier
        } else {
            Self::FromRelayer
        }
    }
}

/// The relayers of a leg, each with the hop a reply reaches it over and its position on the leg.
fn hops_of(leg: &ReturnRelayers) -> impl Iterator<Item = (OffchainPublicKey, Hop, usize)> + '_ {
    relayers_of(leg)
        .enumerate()
        .map(|(position, relayer)| (relayer, Hop::at(position), position))
}

impl RelayerHealth {
    /// Records that the reply over `later` came home `by` after the one over `earlier`, which took
    /// `winning_round_trip`, both on SURBs of one packet. Relayers on both legs cancel out.
    pub(crate) fn record_race(
        &self,
        later: &ReturnRelayers,
        later_surb: HoprSurbId,
        earlier: &ReturnRelayers,
        winning_round_trip: Duration,
        by: Duration,
    ) {
        let (at, winning_round_trip) = (Instant::now(), winning_round_trip.as_secs_f64());
        let race = |margin| Race {
            at,
            margin,
            winning_round_trip,
        };
        for relayer in relayers_of(later) {
            if let Some(mut history) = self.relayers.get_mut(&relayer) {
                history.open.remove(&later_surb);
                history.open_legs.remove(&later_surb);
                history.open_exits.remove(&later_surb);
            }
            if !earlier.contains(&Some(relayer)) {
                self.record(relayer, race(by.as_secs_f64()));
            }
        }
        for relayer in relayers_of(earlier).filter(|relayer| !later.contains(&Some(*relayer))) {
            self.record(relayer, race(-by.as_secs_f64()));
        }
    }

    /// [`open_race_to`](Self::open_race_to) for a reply whose Exit is not known.
    #[cfg(test)]
    pub(crate) fn open_race(
        &self,
        waiting: &ReturnRelayers,
        surb: HoprSurbId,
        home: &ReturnRelayers,
        winning_round_trip: Duration,
    ) {
        self.open_race_to(0, waiting, surb, home, winning_round_trip);
    }

    /// Records that the reply over `home` came home in `winning_round_trip` while `surb`, over
    /// `waiting`, is still out, the reply of the Exit `exit`.
    pub(crate) fn open_race_to(
        &self,
        exit_tag: u32,
        waiting: &ReturnRelayers,
        surb: HoprSurbId,
        home: &ReturnRelayers,
        winning_round_trip: Duration,
    ) {
        let race = Race {
            at: Instant::now(),
            margin: 0.0,
            winning_round_trip: winning_round_trip.as_secs_f64(),
        };
        // On both legs over the same hop, a relayer cancels out. Over its two hops it does not: the hop the
        // reply is out on is not the one the partner came home over.
        let on_both = |relayer: &OffchainPublicKey, hop: &Hop| {
            hops_of(home).any(|(other, other_hop, _)| other == *relayer && other_hop == *hop)
        };
        for (relayer, _, position) in hops_of(waiting).filter(|(relayer, hop, _)| !on_both(relayer, hop)) {
            let mut history = self.relayers.entry(relayer).or_default();
            history.open.insert(surb, race);
            history.open_legs.insert(surb, (*waiting, position));
            if exit_tag != 0 {
                history.open_exits.insert(surb, exit_tag);
            }
        }
    }

    /// Drops the race `surb`, over `waiting`, opened without settling or booking it: its record is gone
    /// before its reply could close it, so the race says nothing about the relayers.
    fn discard_race(&self, waiting: &ReturnRelayers, surb: &HoprSurbId) {
        for relayer in relayers_of(waiting) {
            if let Some(mut history) = self.relayers.get_mut(&relayer) {
                history.open.remove(surb);
                history.open_legs.remove(surb);
                history.open_exits.remove(surb);
            }
        }
    }

    /// [`discard_race`](Self::discard_race) for the relayers on `waiting` that a reply on a SURB minted at
    /// `minted_at` is news about (see [`Self::is_fresh_for`]), the filter `note_home` applies.
    fn discard_race_if_fresh(&self, waiting: &ReturnRelayers, surb: &HoprSurbId, minted_at: Instant) {
        for relayer in relayers_of(waiting).filter(|relayer| self.is_fresh_for(relayer, minted_at)) {
            if let Some(mut history) = self.relayers.get_mut(&relayer) {
                history.open.remove(surb);
                history.open_legs.remove(surb);
                history.open_exits.remove(surb);
            }
        }
    }

    fn record(&self, relayer: OffchainPublicKey, race: Race) {
        let mut history = self.relayers.entry(relayer).or_default();
        history.races.push_back(race);
        let memory = history.memory;
        if !memory.is_zero() {
            history.forget_older_than(memory);
        }
    }

    /// Our own connection to a neighbour came or went.
    pub fn set_neighbour_connected(&self, neighbour: OffchainPublicKey, connected: bool) {
        let changed = if connected {
            self.lost_neighbours.remove(&neighbour).is_some()
        } else {
            self.lost_neighbours.insert(neighbour)
        };
        if changed {
            self.neighbours_changed.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a neighbour came or went since the last call.
    pub fn take_neighbour_change(&self) -> bool {
        self.neighbours_changed.swap(false, Ordering::Relaxed)
    }

    /// Records that a reply came home now, through any relayer, for any session.
    pub(crate) fn record_reply(&self) {
        self.record_reply_at(Instant::now());
    }

    fn record_reply_at(&self, at: Instant) {
        let ms = u64::try_from(at.saturating_duration_since(self.last_reply.epoch).as_millis()).unwrap_or(u64::MAX - 1);
        self.last_reply
            .since_epoch_ms_plus_one
            .fetch_max(ms + 1, Ordering::Relaxed);
    }

    /// When a reply last came home, to millisecond resolution, or `None` if none has.
    fn last_reply(&self) -> Option<Instant> {
        let stored = self.last_reply.since_epoch_ms_plus_one.load(Ordering::Relaxed);
        stored
            .checked_sub(1)
            .and_then(|ms| self.last_reply.epoch.checked_add(Duration::from_millis(ms)))
    }

    /// Whether any relayer is judged dead or on probation: when none is, there is nothing to write off.
    pub fn any_known_dead(&self) -> bool {
        !self.dead.is_empty() || !self.probation.is_empty()
    }

    /// Whether the relayer is judged dead or on probation after such a verdict: its SURBs are written
    /// off either way.
    fn is_known_dead(&self, relayer: &OffchainPublicKey) -> bool {
        self.dead.contains(relayer) || self.probation.contains(relayer)
    }

    /// Known dead and old enough to act on: on probation, or dead with a verdict that a flush at
    /// least `VERDICT_CONFIRMATION` after it found still standing (`refresh` marks that, before any
    /// re-plan of the same flush, so a slow re-plan cannot stand in for the second look).
    fn is_confirmed_dead(&self, relayer: &OffchainPublicKey) -> bool {
        self.probation.contains(relayer) || (self.dead.contains(relayer) && self.confirmed.contains(relayer))
    }

    /// A reply on a SURB minted at `minted_at` came home over `leg`: every relayer on it that the reply
    /// is news about (see [`Self::is_fresh_for`]) delivered, over the hop it has on this leg. This is what
    /// "home since" means for a black hole (see [`RaceHistory::unanswered`]), whether or not the reply
    /// settled a race.
    fn note_home(&self, leg: &ReturnRelayers, minted_at: Instant) {
        let now = Instant::now();
        for (relayer, hop, _) in hops_of(leg).filter(|(relayer, ..)| self.is_fresh_for(relayer, minted_at)) {
            // Only relayers with races can be black holes, and only they have a history.
            if let Some(mut history) = self.relayers.get_mut(&relayer) {
                history.last_home.insert(hop, now);
            }
        }
    }

    /// A SURB was minted over `leg`: for a relayer on probation that is on it, over the hop its verdict is about
    /// if it is about one (`dead_over`), that SURB is its probe.
    fn note_minted(&self, leg: &ReturnRelayers) {
        if !self.any_on_probation.load(Ordering::Relaxed) {
            return;
        }
        for (relayer, hop, _) in hops_of(leg) {
            // The hop is copied out of its guard before the next access.
            let about = self.dead_over.get(&relayer).map(|over| *over);
            if self.probation.contains(&relayer) && about.is_none_or(|over| over == hop) {
                *self.probed.entry(relayer).or_insert(0) += 1;
            }
        }
    }

    /// A session's SURB generation was advanced: every probe that is out is gone.
    ///
    /// When a generation is advanced the counterparty drops its whole stock, and a probe that is out goes with it,
    /// so it can neither come home nor cost a reply. A relayer waiting on a probe is therefore probed again: its
    /// wait ends, so that the next flush puts it on probation again. A probe counted but not yet acted on by a
    /// flush is forgotten, so that the next SURB minted through the relayer is its probe. The probes are not told apart
    /// by session: with several sessions open, a relayer whose probe went to another counterparty is probed once
    /// more than needed, which costs one reply at most; generation advances are rare (a confirmed verdict per
    /// session and relayer, bounded by `REBUMP_COOLDOWN`, or a repeated StartSession).
    fn probes_wiped(&self) {
        self.probed.clear();
        self.probe_wait.clear();
    }

    /// Records a relayer entering `dead` now, which starts its death.
    fn mark_dead(&self, relayer: OffchainPublicKey) {
        let now = Instant::now();
        self.dead.insert(relayer);
        self.dead_since.insert(relayer, now);
        self.known_dead_since.insert(relayer, now);
    }

    /// Whether a relayer that is a black hole over `hop` only has been one for
    /// [`VERDICT_CONFIRMATION`], with nothing home over it in between. It is suspected from the first
    /// flush that finds it so, and judged at the first one that finds this.
    ///
    /// Over one hop a few late replies are all the evidence there is: only what travels that hop
    /// answers them, not every reply through the relayer as for one judged as a whole. And a path is late
    /// when it is first used, at the start of a session or after its stock was wiped, by up to a second on
    /// a cluster. Measured there with a verdict at the first flush: 136 verdicts in 84 runs on relayers
    /// that had nothing wrong with them, each steering the planner off the relayer, 129 of them gone by
    /// the next flush and 6 lifted before it by a reply over the hop; of the 90 on the relayer that was
    /// cut off, stalled or killed, 5 were gone. So the first flush only suspects, and the planner is not
    /// told. The stock is written off no later for it: that waited for the second flush anyway. A relayer
    /// suspected over the other hop is suspected anew over this one, and has a flush of its own to stand.
    fn has_stood(&self, relayer: &OffchainPublicKey, hop: Hop) -> bool {
        let now = Instant::now();
        let (suspected_over, since) = *self.suspected.entry(*relayer).or_insert((hop, now));
        if suspected_over != hop {
            // A suspicion over the other hop says nothing about this one: this is a new suspicion, with a
            // flush of its own to stand for, not the old one's timestamp.
            self.suspected.insert(*relayer, (hop, now));
            return false;
        }
        let delivered = self
            .relayers
            .get(relayer)
            .is_some_and(|history| history.last_home.get(&hop).is_some_and(|home| *home >= since));
        if delivered {
            // It delivers over it after all: what is overdue now has yet to stand.
            self.suspected.insert(*relayer, (hop, now));
            return false;
        }
        since.elapsed() >= VERDICT_CONFIRMATION
    }

    /// When the relayer's current death began, while it is known dead.
    fn known_dead_since(&self, relayer: &OffchainPublicKey) -> Option<Instant> {
        self.known_dead_since.get(relayer).map(|since| *since)
    }

    /// Whether a reply on a SURB minted at `minted_at` is news about `relayer`. It is, unless the
    /// relayer's verdict was acted on (confirmed, or the relayer is on probation) and the SURB is older
    /// than the verdict. A relayer that is slow rather than dead delivers such replies late, after the
    /// verdict that judged them overdue: they are what the verdict was about, not proof that it ended,
    /// and taking them as proof put a stalling relayer back into routing after every verdict. Before
    /// the verdict is confirmed they still count, so that a relayer that is merely slow is revived by
    /// its own late replies without costing a wipe, and a probe minted after the verdict always counts.
    fn is_fresh_for(&self, relayer: &OffchainPublicKey, minted_at: Instant) -> bool {
        !self.is_confirmed_dead(relayer) || self.known_dead_since(relayer).is_none_or(|since| minted_at >= since)
    }

    /// A reply on a SURB minted at `minted_at` came home over `leg`, so every relayer on it is
    /// delivering: any that was judged dead or on probation is alive again, unless the reply is not news
    /// about it (see [`Self::is_fresh_for`]), or it was judged while delivering over its other hop and
    /// this is that one (`dead_over`). Its health is then what its races say, which still holds the ones
    /// it lost, so it recovers gradually as they are forgotten.
    fn revive_by_reply(&self, leg: &ReturnRelayers, minted_at: Instant) {
        for (relayer, hop, _) in hops_of(leg) {
            // Looked up before it is taken out: this is on the path of every reply, and the sets are
            // empty nearly always.
            if !self.is_known_dead(&relayer) || !self.is_fresh_for(&relayer, minted_at) {
                continue;
            }
            // A verdict about one of its hops is not lifted over the other: it was reached while that one
            // delivered, and a reply over it is what the relayer was doing all along.
            if self.dead_over.get(&relayer).is_some_and(|dead_over| *dead_over != hop) {
                continue;
            }
            let was_dead = self.dead.remove(&relayer).is_some();
            self.dead_since.remove(&relayer);
            self.known_dead_since.remove(&relayer);
            self.dead_over.remove(&relayer);
            self.confirmed.remove(&relayer);
            self.probe_wait.remove(&relayer);
            self.probed.remove(&relayer);
            let was_on_probation = self.probation.remove(&relayer).is_some();
            if was_dead || was_on_probation {
                tracing::info!(%relayer, on_probation = was_on_probation, "relayer revived by a reply");
            }
        }
    }

    #[cfg(test)]
    fn is_dead(&self, relayer: &OffchainPublicKey) -> bool {
        self.dead.contains(relayer)
    }

    #[cfg(test)]
    fn is_on_probation(&self, relayer: &OffchainPublicKey) -> bool {
        self.probation.contains(relayer)
    }

    /// Re-judges every relayer once per flush; returns `(relayer, previous, current)` health changes for
    /// the graph, dead being `0.0` and probation `PROBATION_HEALTH`. A race open longer than a SURB is
    /// remembered counts as lost by that long. `memory`: margins a race is remembered for, `0` for dead,
    /// on probation or healthy.
    ///
    /// A relayer is alive until it is a black hole, which makes it dead. Its verdict does not end with the
    /// condition: once no overdue reply is out any more (and its wait is over, if a probe went out through it
    /// before) it goes on probation instead, and stays there until a probe is out, a SURB minted through it. The
    /// next flush then puts it back to dead, without a new SURB generation, for `PROBE_WAIT`: a minute. A reply on a
    /// SURB minted after the verdict revives it whenever it comes home through it (`revive_by_reply`,
    /// `is_fresh_for`), a probe's above all. One on probation that is a black hole again is dead again. A new SURB
    /// generation takes the probe with it, and ends the wait (`probes_wiped`).
    pub fn refresh(&self, memory: u32) -> Vec<(OffchainPublicKey, f64, f64)> {
        let last_reply = self.last_reply();
        let forward_judged = self.forward_judged.read();
        // The bar of the best-measured relayer, for those with too short a history of their own.
        let fallback_usual = self
            .relayers
            .iter()
            .filter_map(|entry| entry.usual_margin())
            .max_by(f64::total_cmp);
        // Relayers whose overdue replies would make them black holes: their unanswered replies, and every
        // reply still out on a leg through them.
        // Every relayer's bar: a reply is held to that of the slowest relayer on its leg.
        let bars: HashMap<OffchainPublicKey, f64> = self
            .relayers
            .iter()
            .filter_map(|entry| entry.bar(fallback_usual).map(|bar| (*entry.key(), bar)))
            .collect();
        let mut suspects: Vec<Suspect<OffchainPublicKey>> = Vec::new();
        let mut unanswered_legs: HashMap<HoprSurbId, ReturnRelayers> = HashMap::new();
        let mut hop_at_fault: HashMap<OffchainPublicKey, Hop> = HashMap::new();
        for mut entry in self.relayers.iter_mut() {
            // A race open past the time a SURB is remembered is lost, by that long: the relayer keeps
            // a health that low until it proves otherwise, rather than being forgiven by expiry.
            let mut lost = Vec::new();
            entry.open.retain(|_, race| {
                let open = race.at.elapsed() <= PENDING_SURB_TTL;
                if !open {
                    lost.push(Race {
                        at: Instant::now(),
                        margin: PENDING_SURB_TTL.as_secs_f64(),
                        ..*race
                    });
                }
                open
            });
            entry.races.extend(lost);
            let RaceHistory {
                open,
                open_legs,
                open_exits,
                last_home,
                ..
            } = &mut *entry;
            open_legs.retain(|surb, _| open.contains_key(surb));
            open_exits.retain(|surb, _| open.contains_key(surb));
            // No race stays open for longer than that, so an older reply answers none.
            last_home.retain(|_, home| home.elapsed() <= PENDING_SURB_TTL);
            let unanswered = entry.unanswered(last_reply, fallback_usual, &bars);
            // The overdue replies of an Exit that the forward receipts have judged this relayer for count alone too
            let judged_replies: Vec<(HoprSurbId, Instant)> = if forward_judged.is_empty() {
                Vec::new()
            } else {
                unanswered
                    .iter()
                    .filter(|(surb, _)| {
                        entry
                            .open_exits
                            .get(surb)
                            .is_some_and(|exit| forward_judged.contains(&(*exit, *entry.key())))
                    })
                    .copied()
                    .collect()
            };
            let assess = |replies: &[(HoprSurbId, Instant)], min_races: usize, min_over_one_hop: usize| {
                let (hop, (ids, needed)) = match entry.hop_at_fault(replies) {
                    // Delivering over its other hop, and enough overdue over this one to suspect it over it.
                    Some(hop) if replies.len() >= min_over_one_hop => (
                        Some(hop),
                        (replies.iter().map(|(surb, _)| *surb).collect(), min_over_one_hop),
                    ),
                    // As a whole it is judged on the replies that nothing through it has come home after.
                    _ => (None, (entry.unanswered_at_all(replies), min_races)),
                };
                (ids.len() >= needed).then_some((hop, ids, needed))
            };
            let verdict = assess(&unanswered, MIN_RACES, MIN_RACES_OVER_ONE_HOP).or_else(|| {
                (!judged_replies.is_empty())
                    .then(|| assess(&judged_replies, 1, 1))
                    .flatten()
            });
            if let Some((hop, unanswered, needed)) = verdict {
                if let Some(hop) = hop {
                    hop_at_fault.insert(*entry.key(), hop);
                }
                let open = entry
                    .open
                    .keys()
                    .map(|surb| (*surb, entry.open_legs.get(surb).map_or(0, |(_, position)| *position)))
                    .collect();
                unanswered_legs.extend(
                    unanswered
                        .iter()
                        .filter_map(|surb| entry.open_legs.get(surb).map(|(leg, _)| (*surb, *leg))),
                );
                suspects.push(Suspect {
                    relayer: *entry.key(),
                    unanswered,
                    open,
                    needed,
                });
            }
        }
        for suspect in &mut suspects {
            suspect.note_legs(&unanswered_legs);
        }
        let black_holes = explain_away(suspects, |relayer| self.is_known_dead(relayer));
        let now = Instant::now();
        self.dead.retain(|relayer| {
            let still = black_holes.contains(relayer) || self.probe_wait.get(relayer).is_some_and(|until| *until > now);
            if still {
                // Still standing at a flush `VERDICT_CONFIRMATION` after it: from now on it is acted on.
                if self
                    .dead_since
                    .get(relayer)
                    .is_some_and(|since| since.elapsed() >= VERDICT_CONFIRMATION)
                {
                    self.confirmed.insert(*relayer);
                }
            } else if self.confirmed.remove(relayer).is_some() {
                tracing::info!(%relayer, "dead verdict lapsed into probation");
                self.dead_since.remove(relayer);
                // A stale count from an earlier probation must not end this one before its probe is minted.
                self.probed.remove(relayer);
                self.probation.insert(*relayer);
            } else {
                // Gone before the second look: the verdict never held, and nothing was written off or
                // advanced for it, so there is nothing to probe either.
                tracing::info!(%relayer, "dead verdict withdrawn before it was confirmed");
                self.dead_since.remove(relayer);
                self.known_dead_since.remove(relayer);
                self.dead_over.remove(relayer);
                self.probe_wait.remove(relayer);
                self.probed.remove(relayer);
            }
            still
        });
        let back_from_probation: Vec<OffchainPublicKey> = self
            .probation
            .iter()
            .filter(|relayer| black_holes.contains(relayer))
            .map(|relayer| *relayer)
            .collect();
        for relayer in back_from_probation {
            tracing::info!(%relayer, "relayer on probation judged dead again");
            self.probation.remove(&relayer);
            // Probation is a standing verdict already: no second flush to wait for.
            self.dead.insert(relayer);
            self.confirmed.insert(relayer);
            self.dead_since.insert(
                relayer,
                Instant::now()
                    .checked_sub(VERDICT_CONFIRMATION)
                    .unwrap_or_else(Instant::now),
            );
        }
        // A probe is out through these: back to dead until the wait is over, then on probation again.
        let probed: Vec<(OffchainPublicKey, u32)> =
            self.probed.iter().map(|entry| (*entry.key(), *entry.value())).collect();
        for (relayer, _) in &probed {
            self.probed.remove(relayer);
        }
        for (relayer, probes) in probed {
            if self.probation.remove(&relayer).is_none() {
                continue;
            }
            self.dead.insert(relayer);
            self.confirmed.insert(relayer);
            self.dead_since.insert(
                relayer,
                Instant::now()
                    .checked_sub(VERDICT_CONFIRMATION)
                    .unwrap_or_else(Instant::now),
            );
            self.probe_wait.insert(relayer, now + PROBE_WAIT);
            tracing::info!(
                %relayer,
                probes,
                "probe out through a relayer on probation, dead again until its verdict lapses"
            );
        }
        for relayer in &black_holes {
            if self.is_known_dead(relayer) {
                continue;
            }
            match hop_at_fault.remove(relayer) {
                // Nothing home through it at all: judged now, and acted on if the next flush finds the
                // verdict standing.
                None => {
                    tracing::info!(%relayer, "relayer judged dead");
                    self.mark_dead(*relayer);
                }
                // Delivering over its other hop: judged once that has stood for a flush, which is the
                // second look already, so it is acted on at this one.
                Some(hop) if self.has_stood(relayer, hop) => {
                    tracing::info!(%relayer, over = ?hop, "relayer judged dead");
                    self.mark_dead(*relayer);
                    self.confirmed.insert(*relayer);
                    self.dead_over.insert(*relayer, hop);
                }
                Some(_) => {}
            }
        }
        // A suspicion the next flush does not find standing is dropped; nothing was published for it.
        self.suspected
            .retain(|relayer, _| black_holes.contains(relayer) && !self.is_known_dead(relayer));
        self.any_on_probation
            .store(!self.probation.is_empty(), Ordering::Relaxed);

        let judged: HashMap<OffchainPublicKey, Judgement> = self
            .relayers
            .iter()
            .map(|entry| *entry.key())
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|relayer| self.judge(&relayer, memory).map(|judgement| (relayer, judgement)))
            .collect();
        // A relayer gone from the paths races no more; its history only grows the map.
        self.relayers.retain(|_, history| {
            !history.open.is_empty()
                || history
                    .races
                    .back()
                    .is_some_and(|race| race.at.elapsed() <= history.memory.max(PENDING_SURB_TTL))
        });
        let unit = judged
            .values()
            .map(|judgement| judgement.fastest)
            .min_by(f64::total_cmp);

        let relayers: std::collections::HashSet<OffchainPublicKey> = judged
            .keys()
            .copied()
            .chain(self.published.iter().map(|entry| *entry.key()))
            .chain(self.dead.iter().map(|relayer| *relayer))
            .chain(self.probation.iter().map(|relayer| *relayer))
            .collect();

        let mut changed = Vec::new();
        for relayer in relayers {
            let previous = self.published.get(&relayer).map_or(1.0, |health| *health);
            let current = match (judged.get(&relayer), unit) {
                _ if self.dead.contains(&relayer) => 0.0,
                _ if self.probation.contains(&relayer) => PROBATION_HEALTH,
                (Some(judgement), Some(unit)) if memory > 0 => {
                    if previous > 0.0 && judgement.indistinct(unit).contains(&previous) {
                        continue;
                    }
                    judgement.health(unit)
                }
                _ => 1.0,
            };
            if current == previous {
                continue;
            }
            if current < 1.0 {
                self.published.insert(relayer, current);
            } else {
                self.published.remove(&relayer);
            }
            changed.push((relayer, previous, current));
        }
        changed
    }

    /// Margin, its uncertainty and fastest round-trip. Races are remembered for `memory` times
    /// margin plus spread, so the window scales with the relayer.
    fn judge(&self, relayer: &OffchainPublicKey, memory: u32) -> Option<Judgement> {
        let mut history = self.relayers.get_mut(relayer)?;
        let remembered = history.memory;
        let recent = |race: &Race| remembered.is_zero() || race.at.elapsed() <= remembered;
        let still_out = history.open.values().filter(|race| recent(race)).map(|race| Race {
            margin: race.at.elapsed().as_secs_f64(),
            ..*race
        });
        let races: Vec<Race> = history
            .races
            .iter()
            .rev()
            .enumerate()
            .take_while(|(i, race)| *i < MIN_RACES || recent(race))
            .map(|(_, race)| *race)
            .chain(still_out)
            .collect();
        if races.len() < MIN_RACES {
            return None;
        }
        let mut margins: Vec<f64> = races.iter().map(|race| race.margin).collect();
        let margin = median(&mut margins);
        let spread = median(&mut margins.iter().map(|m| (m - margin).abs()).collect::<Vec<_>>());
        history.memory = Duration::from_secs_f64(f64::from(memory) * (margin.abs() + spread));
        let memory = history.memory;
        history.forget_older_than(memory);

        let fastest = races
            .iter()
            .map(|race| race.winning_round_trip)
            .fold(f64::INFINITY, f64::min);
        Some(Judgement {
            margin,
            uncertainty: spread / (races.len() as f64).sqrt(),
            fastest,
        })
    }
}

/// Lower median; `values` must not be empty.
fn median(values: &mut [f64]) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    values[(values.len() - 1) / 2]
}

/// Reads path slots out of a network graph.
pub fn path_slots_of<G>(graph: G) -> PathSlotResolver
where
    G: NetworkGraphView<NodeId = OffchainPublicKey> + Send + Sync + 'static,
{
    Arc::new(move |key| graph.path_slot(key))
}

/// Builds the [`PathId`] of a leg from the nodes it visits.
///
/// Returns `None` if any node is unknown to the graph or the leg is longer than a [`PathId`] can
/// hold -- in both cases the id would name edges the round-trip did not use, which is worse than
/// reporting nothing.
fn path_id(slots: &PathSlotResolver, nodes: impl IntoIterator<Item = OffchainPublicKey>) -> Option<PathId> {
    let mut id = [0u64; PATH_ID_SLOTS];
    let mut len = 0;

    for node in nodes {
        if len == PATH_ID_SLOTS {
            return None;
        }
        id[len] = slots(&node)?;
        len += 1;
    }

    (len > 1).then_some(id)
}

/// Derives both legs of a round-trip from the routing that produced the SURB.
///
/// The forward leg starts at us and ends at the destination; the reply leg starts at that same
/// destination and ends back at us. Joining them at the destination is what lets the graph credit
/// the whole loop, and it is why the forward path's last hop seeds the reply leg.
fn round_trip_paths(
    slots: &PathSlotResolver,
    me: &OffchainPublicKey,
    forward: &[OffchainPublicKey],
    reply: &[OffchainPublicKey],
) -> Option<ForwardAndReturnPath> {
    let destination = *forward.last()?;

    Some(ForwardAndReturnPath {
        forward: path_id(slots, std::iter::once(*me).chain(forward.iter().copied()))?,
        reply: path_id(slots, std::iter::once(destination).chain(reply.iter().copied()))?,
    })
}

/// `record_edge` is generic over peer and path telemetry that a SURB observation does not carry.
///
/// These are uninhabited, so they satisfy the bounds without claiming a round-trip has neighbour or
/// probe telemetry attached.
#[derive(Debug, Clone)]
pub enum NoPeerTelemetry {}

impl MeasurablePeer for NoPeerTelemetry {
    fn peer(&self) -> &OffchainPublicKey {
        match *self {}
    }

    fn rtt(&self) -> Duration {
        match *self {}
    }
}

/// Counterpart to [`NoPeerTelemetry`] for the path half of `record_edge`.
#[derive(Debug, Clone)]
pub enum NoPathTelemetry {}

impl MeasurablePath for NoPathTelemetry {
    fn id(&self) -> &[u8] {
        match *self {}
    }

    fn path(&self) -> &[u8] {
        match *self {}
    }

    fn timestamp(&self) -> u128 {
        match *self {}
    }
}

/// Turns accumulated counts into graph observations.
///
/// Separate from the flush task itself so the batching can be tested without a timer.
pub fn flush_into<G>(registry: &SurbRoundTripRegistry, graph: &G, timestamp: u128)
where
    G: hopr_api::graph::NetworkGraphUpdate,
{
    let (mut legs, mut total_expected, mut total_observed) = (0usize, 0u64, 0u64);

    for (paths, expected, observed) in registry.drain() {
        legs += 1;
        total_expected += expected;
        total_observed += observed;
        // Per-pair details belong at TRACE; bounded sibling comparisons are supplied to
        // the periodic state reporter independently of this graph telemetry drain.
        tracing::trace!(
            forward = ?paths.forward,
            reply = ?paths.reply,
            expected,
            observed,
            "surb round-trip pair"
        );
        graph.record_edge::<NoPeerTelemetry, NoPathTelemetry>(MeasurableEdge::Surb(SurbTelemetry {
            paths,
            timestamp,
            expected,
            observed,
        }));
    }

    if legs == 0 {
        // An idle node flushes every interval; an INFO line for nothing would bury the ones that count.
        tracing::trace!("surb round-trip flush tick: nothing to flush");
        return;
    }

    {
        // One aggregate line per interval rather than one per pair of legs.
        tracing::info!(
            legs,
            expected = total_expected,
            observed = total_observed,
            "surb round-trip flush tick"
        );
    }
}

/// Re-judges relayer health (first refreshing the forward-receipt state, which lifts expired forward
/// verdicts before they are read), records what changed in the graph, and re-plans when it or a neighbour
/// changed, before writing off the SURBs of relayers judged dead. Recording precedes the re-plan, so
/// the re-plan already avoids them; the write-off follows it, so the refill goes over new paths.
///
/// Returns the sessions whose SURB generation the caller should advance, as reported by
/// [`SurbRoundTripRegistry::write_off_dead`]. At `weight` `0` nothing is written off and none is returned.
///
/// `covered` says whether a session's counterparty has the dead relayers covered, in which case the session is not
/// returned (see `SurbRoundTripRegistry::write_off`).
pub async fn refresh_relayer_health<G, F>(
    registry: &SurbRoundTripRegistry,
    graph: &G,
    memory: u32,
    weight: f64,
    covered: impl Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover + Send + 'static,
    replan: impl FnOnce() -> F,
) -> Vec<HoprPseudonym>
where
    G: hopr_api::graph::NetworkGraphUpdate,
    F: std::future::Future<Output = ()>,
{
    let health = &registry.relayer_health;
    if let Some(forward) = registry.forward() {
        // Lifts the forward verdicts past their TTL first: only an active one lowers the reply threshold
        forward.refresh();
        *health.forward_judged.write() = forward
            .judged_pairs()
            .into_iter()
            .map(|(exit, relayer)| (exit_tag(&exit), relayer))
            .collect();
    }
    let changed = health.refresh(memory);
    // The verdicts themselves are logged where they are reached, in `refresh`.
    for (relayer, previous, current) in &changed {
        tracing::debug!(%relayer, previous, current, "relayer health changed");
    }
    // Every judged relayer on every flush, not only the changes: the graph keeps health on edges, and
    // an edge added since the last change would otherwise carry none.
    let healths: Vec<(OffchainPublicKey, f64)> = health
        .published
        .iter()
        .map(|entry| (*entry.key(), *entry.value()))
        .chain(
            changed
                .iter()
                .filter(|(.., current)| *current >= 1.0)
                .map(|(relayer, _, current)| (*relayer, *current)),
        )
        .map(|(relayer, health)| (relayer, health.powf(weight)))
        .collect();
    if !healths.is_empty() {
        graph.record_nodes_health(&healths);
    }
    if health.take_neighbour_change() || !changed.is_empty() {
        replan().await;
    }
    // Weight `0` switches the mitigation off: the verdicts are neither written off nor reported, so no
    // SURB generation is advanced.
    if weight == 0.0 {
        return Vec::new();
    }
    // The housekeeping is cheap and runs here. The walk of the pending map is not, so it is skipped while
    // no relayer is known dead, and runs on the blocking pool otherwise: it takes some 10 ms at the
    // 256 MiB budget and the pool is shared with the packet crypto, so it must not hold a runtime
    // worker either. The only failure is a full pool refusing the task before it runs, which leaves the
    // sessions unbumped this tick and the next flush retries.
    registry.age_write_offs();
    if !health.any_known_dead() {
        return Vec::new();
    }
    let registry = registry.clone();
    hopr_utils::parallelize::cpu::spawn_blocking(move || registry.write_off_dead_stock(&covered), "surb_write_off_dead")
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "SURB write-off deferred to the next flush");
            Vec::new()
        })
}

/// Decides whether a session's dead verdict on a relayer is covered: with the switch on, what the counterparty `says`
/// for that relayer (since when it set it aside, or that it sends notices); with it off, `Cover::Unknown`, so nothing
/// is covered or waited for and every verdict advances the generation.
pub(crate) fn cover_predicate(
    enabled: bool,
    says: impl Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
) -> impl Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover {
    move |pseudonym, relayer| {
        if enabled {
            says(pseudonym, relayer)
        } else {
            Cover::Unknown
        }
    }
}

/// Advances the SURB generation of each session a dead verdict `reached`: the session's balancer is told its
/// counterparty's stock is gone (`on_wiped`, `false` for a session the manager no longer knows, which is then only
/// forgotten) and the store's generation is advanced (`bump`, returning the new one). A covered session is not in
/// `reached` (see `SurbRoundTripRegistry::write_off`), so neither call is made for it.
pub(crate) fn advance_reached_sessions(
    reached: Vec<HoprPseudonym>,
    mut on_wiped: impl FnMut(&HoprPseudonym) -> bool,
    mut bump: impl FnMut(&HoprPseudonym) -> u8,
    mut forget: impl FnMut(&HoprPseudonym),
) {
    for pseudonym in reached {
        if !on_wiped(&pseudonym) {
            forget(&pseudonym);
            continue;
        }
        let generation = bump(&pseudonym);
        tracing::info!(
            %pseudonym,
            generation,
            "dead relayer verdict: SURB generation advanced, the counterparty drops its stock on the next push"
        );
    }
}

/// The invalid SURBs to hand each session this tick: every current mark, re-applied so a session
/// opened since picks it up, and `(0, 0.0)` for sessions whose mark has gone.
pub fn invalid_updates(
    previous: &HashMap<HoprPseudonym, (u64, f64)>,
    current: &HashMap<HoprPseudonym, (u64, f64)>,
) -> Vec<(HoprPseudonym, (u64, f64))> {
    current
        .iter()
        .map(|(session, invalid)| (*session, *invalid))
        .chain(
            previous
                .keys()
                .filter(|session| !current.contains_key(session))
                .map(|session| (*session, (0, 0.0))),
        )
        .collect()
}

/// Wraps a codec so the SURBs it mints and consumes are counted per pair of legs.
///
/// Encoding and decoding are otherwise passed straight through; a failure to attribute a round-trip
/// never fails a packet.
#[derive(Clone)]
pub struct SurbTelemetryCodec<C> {
    inner: C,
    me: OffchainPublicKey,
    slots: PathSlotResolver,
    registry: SurbRoundTripRegistry,
}

impl<C: std::fmt::Debug> std::fmt::Debug for SurbTelemetryCodec<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The slot resolver is a closure and has nothing meaningful to show.
        f.debug_struct("SurbTelemetryCodec")
            .field("inner", &self.inner)
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl<C> SurbTelemetryCodec<C> {
    /// Wraps `inner`, resolving path slots with `slots` and accumulating into `registry`.
    pub fn new(inner: C, me: OffchainPublicKey, slots: PathSlotResolver, registry: SurbRoundTripRegistry) -> Self {
        Self {
            inner,
            me,
            slots,
            registry,
        }
    }

    /// Associates freshly minted SURBs with the legs they were minted over.
    ///
    /// Opener order is significant, so the ids zip positionally with the return paths that produced
    /// them.
    fn on_minted(&self, routing: &ResolvedTransportRouting<HoprSurb>, minted: &[HoprSurbId]) {
        let ResolvedTransportRouting::Forward {
            pseudonym,
            forward_path,
            return_paths,
        } = routing
        else {
            return;
        };

        let forward: Vec<_> = forward_path.transport_path().iter().copied().collect();
        let Some(destination) = forward.last().copied() else {
            return;
        };

        tracing::trace!(
            minted = minted.len(),
            return_paths = return_paths.len(),
            forward_hops = forward.len(),
            "surb mint seen by telemetry"
        );

        let replies: Vec<Vec<OffchainPublicKey>> = return_paths
            .iter()
            .map(|return_path| return_path.transport_path().iter().copied().collect())
            .collect();
        // A reply leg is `[R, ..., me]`: everything before us is a relayer a late or missing reply
        // implicates. A direct reply has none.
        let return_relayers: Vec<ReturnRelayers> = replies
            .iter()
            .map(|reply| {
                let mut relayers = [None; PATH_ID_SLOTS];
                for (slot, relayer) in relayers.iter_mut().zip(&reply[..reply.len().saturating_sub(1)]) {
                    *slot = Some(*relayer);
                }
                relayers
            })
            .collect();
        let partners = race_partners(minted, &return_relayers);
        let minted_at = Instant::now();

        for (i, surb_id) in minted.iter().enumerate().take(replies.len()) {
            let Some(paths) = round_trip_paths(&self.slots, &self.me, &forward, &replies[i]) else {
                tracing::trace!(reply_hops = replies[i].len(), "surb round-trip legs did not resolve");
                continue;
            };
            self.registry.relayer_health.note_minted(&return_relayers[i]);

            self.registry.record_minted(paths, 1, destination);
            self.registry.remember(
                *surb_id,
                PendingSurb {
                    exit_tag: exit_tag(&destination),
                    paths,
                    pseudonym: *pseudonym,
                    return_relayers: return_relayers[i],
                    minted_at,
                    partner: partners[i],
                    pair_index: i % 2,
                    partner_replied: None,
                },
            );
        }
    }

    /// Credits the legs a reply came back on, and settles its race once the partner's is home too.
    fn on_replied(&self, surb_id: &HoprSurbId) {
        let health = &self.registry.relayer_health;
        // Only a reply on a SURB we minted gets here (its opener resolved), so whatever it says about
        // its legs, it is the network delivering: including one whose association has gone.
        health.record_reply();
        // A SURB is single-use, so the association is consumed with it.
        let Some(pending) = self.registry.pending.remove(surb_id) else {
            // Written off because its relayer was judged dead, or wiped with its Session's stock, and
            // spent by the counterparty all the same: a probe through a relayer on probation arrives
            // like this, and so does a SURB spent before the new generation reached the counterparty.
            // Its legs are not credited, the expectation was written off with it, but it proves its
            // relayers are delivering: those it is news about (see `RelayerHealth::is_fresh_for`).
            if let Some((leg, minted_at)) = self.registry.written_off_legs.remove(surb_id) {
                // A covered SURB (see `CoverLease`): a reply through its relayer for the session's lease.
                if self.registry.unsettled_leases.load(Ordering::Relaxed) > 0
                    && let Some((_, session)) = self.registry.covered_ids.remove(surb_id)
                {
                    self.registry
                        .note_reply_for_covers(&session, relayers_of(&leg).next().as_ref());
                }
                health.note_home(&leg, minted_at);
                // A race may still be open on this SURB: its partner came home first and it was then
                // written off, which keeps the race (see `open_race`). Its reply is the one thing
                // that can close it, and it is home, so the race is over; left open it would be booked
                // as lost by a minute against relayers that just delivered, and a wipe moves a whole
                // stock's legs here, healthy ones included. Only for the relayers the reply is news
                // about, as for `note_home`: a stale reply is no evidence for a relayer whose verdict is
                // confirmed, so its race stays open and is booked as lost, as that verdict intends.
                health.discard_race_if_fresh(&leg, surb_id, minted_at);
                health.revive_by_reply(&leg, minted_at);
            } else {
                tracing::trace!("reply on a surb with no pending legs");
            }
            return;
        };
        self.registry.record_observed(pending.paths, 1);
        self.registry.note_reply_for_covers(
            &pending.pseudonym,
            relayers_of(&pending.return_relayers).next().as_ref(),
        );

        // Every relayer on its leg is delivering: a dead verdict or probation on one of them ends, unless
        // the SURB is older than a verdict already acted on (see `RelayerHealth::is_fresh_for`).
        health.note_home(&pending.return_relayers, pending.minted_at);
        health.revive_by_reply(&pending.return_relayers, pending.minted_at);
        // Only a SURB the replier's pop order makes attributable settles: the other may have waited in
        // the replier's store.
        if let Some((partner_relayers, partner_home)) = pending.partner_replied {
            if !self.registry.judges(pending.pair_index) {
                return;
            }
            health.record_race(
                &pending.return_relayers,
                *surb_id,
                &partner_relayers,
                partner_home.duration_since(pending.minted_at),
                partner_home.elapsed(),
            );
        } else if let Some(partner) = pending.partner {
            // Changed in place under the map's lock and never inserted: a partner that a concurrent decode
            // consumed is not there to find, and stays gone. Reading it, changing it and putting it back
            // would resurrect it, and a race opened on a record nothing can close is booked as a loss
            // against a healthy relayer.
            let home = Instant::now();
            let waiting = self.registry.pending.update(&partner, |waiting| {
                waiting.partner_replied = Some((pending.return_relayers, home));
                *waiting
            });
            if let Some(waiting) = waiting {
                if !self.registry.judges(waiting.pair_index) {
                    return;
                }
                self.registry.open_race_to(
                    waiting.exit_tag,
                    &waiting.return_relayers,
                    partner,
                    &pending.return_relayers,
                    home.duration_since(pending.minted_at),
                );
            }
        }
    }
}

/// The SURB each one races: its neighbour in mint order (first with second, third with fourth),
/// when both return over relayers and not over the same ones.
fn race_partners(minted: &[HoprSurbId], return_relayers: &[ReturnRelayers]) -> Vec<Option<HoprSurbId>> {
    (0..minted.len())
        .map(|i| {
            let neighbour = i ^ 1;
            match (return_relayers.get(i), return_relayers.get(neighbour)) {
                (Some(own), Some(other)) if own[0].is_some() && other[0].is_some() && own != other => {
                    minted.get(neighbour).copied()
                }
                _ => None,
            }
        })
        .collect()
}

impl<C> PacketEncoder for SurbTelemetryCodec<C>
where
    C: PacketEncoder,
{
    type Error = C::Error;

    fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
        &self,
        data: T,
        routing: ResolvedTransportRouting<HoprSurb>,
        signals: S,
        generation: Option<u8>,
    ) -> Result<OutgoingPacket, <Self as PacketEncoder>::Error> {
        // Taken before the data moves: only Session data is receipted.
        let is_session_data = self.registry.forward.is_some()
            && data.as_ref().get(..Tag::SIZE) == Some(&Tag::from(ReservedTag::Session).to_be_bytes()[..]);
        let packet = self.inner.encode_packet(data, routing.clone(), signals, generation)?;
        self.on_minted(&routing, &packet.minted_surbs);
        if let (
            Some(forward),
            true,
            Some(tag),
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path,
                ..
            },
        ) = (
            &self.registry.forward,
            is_session_data,
            packet.forward_receipt_tag,
            &routing,
        ) {
            forward.record(*pseudonym, tag, forward_path.transport_path());
        }
        Ok(packet)
    }

    fn encode_acknowledgements(
        &self,
        acks: &[VerifiedAcknowledgement],
        destination: &OffchainPublicKey,
    ) -> Result<OutgoingPacket, <Self as PacketEncoder>::Error> {
        self.inner.encode_acknowledgements(acks, destination)
    }
}

impl<C> PacketDecoder for SurbTelemetryCodec<C>
where
    C: PacketDecoder,
{
    type Error = C::Error;

    /// Decode a packet and record its reply SURB while keeping routine diagnostics at TRACE.
    fn decode(
        &self,
        sender: PeerId,
        data: Bytes,
    ) -> Result<IncomingPacket, IncomingPacketError<<Self as PacketDecoder>::Error>> {
        let packet = self.inner.decode(sender, data)?;

        if let IncomingPacket::Final(f) = &packet {
            tracing::trace!(on_surb = f.replied_on_surb.is_some(), "final packet decoded");
        }

        if let IncomingPacket::Final(final_packet) = &packet
            && let Some(surb_id) = final_packet.replied_on_surb
        {
            self.on_replied(&surb_id);
        }

        Ok(packet)
    }
}

#[cfg(test)]
mod tests {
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

    /// The trait impls are pass-throughs, so the tests drive the attribution logic directly.
    fn recorder(graph: ChannelGraph) -> SurbTelemetryCodec<()> {
        let me = *graph.identity();
        SurbTelemetryCodec::new((), me, path_slots_of(graph), SurbRoundTripRegistry::default())
    }

    fn surb_id(seed: u8) -> HoprSurbId {
        [seed; SURB_ID_SIZE]
    }

    /// A cluster of `me` plus `count` peers, all known to the graph.
    fn address() -> Address {
        ChainKeypair::random().public().to_address()
    }

    fn graph_with(count: usize) -> (ChannelGraph, OffchainPublicKey, Vec<OffchainPublicKey>) {
        let me = *OffchainKeypair::random().public();
        let graph = ChannelGraph::new(me);

        let peers = (0..count)
            .map(|_| {
                let key = *OffchainKeypair::random().public();
                graph.add_node(key);
                key
            })
            .collect();

        (graph, me, peers)
    }

    /// An encoder that tags every packet, as the real one does for a packet built from a forward path.
    struct TaggedEncoder;

    impl PacketEncoder for TaggedEncoder {
        type Error = std::io::Error;

        fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
            &self,
            _: T,
            _: ResolvedTransportRouting<HoprSurb>,
            _: S,
            _: Option<u8>,
        ) -> Result<OutgoingPacket, Self::Error> {
            Ok(OutgoingPacket {
                next_hop: key(),
                ack_challenge: Default::default(),
                encrypted_pix_share: None,
                data: Bytes::new(),
                minted_surbs: Vec::new(),
                forward_receipt_tag: Some(7),
            })
        }

        fn encode_acknowledgements(
            &self,
            _: &[VerifiedAcknowledgement],
            _: &OffchainPublicKey,
        ) -> Result<OutgoingPacket, Self::Error> {
            Err(std::io::Error::other("unused"))
        }
    }

    #[test]
    fn only_session_data_should_be_recorded_for_receipts() -> anyhow::Result<()> {
        let (graph, _, peers) = graph_with(1);
        let me = *graph.identity();
        let asking = HoprPseudonym::random();
        let routing_of = |pseudonym| ResolvedTransportRouting::Forward {
            pseudonym,
            forward_path: ValidatedPath::direct(peers[0], address()),
            return_paths: vec![],
        };
        let routing = || routing_of(asking);
        let data = |tag: ReservedTag| [Tag::from(tag).to_be_bytes().as_slice(), b"payload"].concat();
        let codec = |enabled| {
            SurbTelemetryCodec::new(
                TaggedEncoder,
                me,
                path_slots_of(graph.clone()),
                SurbRoundTripRegistry::default().with_forward_receipts(enabled),
            )
        };

        let on = codec(true);
        let forward = on.registry.forward().context("receipts on")?;
        // Nothing is recorded for a Session that did not ask for receipts
        on.encode_packet(data(ReservedTag::Session), routing(), PacketSignals::empty(), None)?;
        assert_eq!(0, forward.recorded());
        hopr_transport_session::ForwardReceiptSink::session_started(forward.as_ref(), asking, 1);
        on.encode_packet(
            data(ReservedTag::Session),
            routing_of(HoprPseudonym::random()),
            PacketSignals::empty(),
            None,
        )?;
        assert_eq!(0, forward.recorded(), "nor for another pseudonym");
        for other in [ReservedTag::SessionStart, ReservedTag::Ping] {
            on.encode_packet(data(other), routing(), PacketSignals::empty(), None)?;
        }
        assert_eq!(Some(0), on.registry.forward().map(|forward| forward.recorded()));
        on.encode_packet(data(ReservedTag::Session), routing(), PacketSignals::empty(), None)?;
        assert_eq!(Some(1), on.registry.forward().map(|forward| forward.recorded()));

        let off = codec(false);
        off.encode_packet(data(ReservedTag::Session), routing(), PacketSignals::empty(), None)?;
        assert!(off.registry.forward().is_none());
        Ok(())
    }

    #[test]
    fn drain_should_report_nothing_before_anything_is_recorded() {
        assert!(SurbRoundTripRegistry::default().drain().is_empty());
    }

    #[test]
    fn registry_debug_output_stays_bounded_without_consuming_telemetry() {
        let registry = SurbRoundTripRegistry::default().with_observer(Arc::new(|_| {}));
        assert_eq!(format!("{registry:?}"), "SurbRoundTripRegistry { pairs: 0, .. }");

        let destination = key();
        for peer in 1..=64 {
            registry.record_minted(
                ForwardAndReturnPath {
                    forward: [0, peer, 0, 0, 0],
                    reply: [peer, 0, 0, 0, 0],
                },
                1,
                destination,
            );
        }
        // Debug logs expose only the count, never the per-path map or observer contents.
        assert_eq!(format!("{registry:?}"), "SurbRoundTripRegistry { pairs: 64, .. }");
        let counts = registry.drain();
        assert_eq!(counts.len(), 64);
        assert!(
            counts
                .iter()
                .all(|(_, minted, returned)| (*minted, *returned) == (1, 0))
        );
    }

    #[test]
    fn drain_should_take_the_counts_and_leave_the_entry_empty() {
        let registry = SurbRoundTripRegistry::default();
        let paths = ForwardAndReturnPath {
            forward: [0, 1, 0, 0, 0],
            reply: [1, 0, 0, 0, 0],
        };

        registry.record_expected(paths, 3);
        registry.record_observed(paths, 2);

        assert_eq!(vec![(paths, 3, 2)], registry.drain());
        // Counts belong to the interval that produced them, so a second flush must not re-report.
        assert!(registry.drain().is_empty());
    }

    /// A few to a few dozen milliseconds: what healthy relayers win or lose a race by.
    fn jitter(i: u64) -> Duration {
        Duration::from_millis(5 + i * 7 % 40)
    }

    /// The round-trip of the faster reply in the races below.
    const ROUND_TRIP: Duration = Duration::from_millis(200);

    fn key() -> OffchainPublicKey {
        *OffchainKeypair::random().public()
    }

    fn leg(relayers: &[OffchainPublicKey]) -> ReturnRelayers {
        let mut leg = [None; PATH_ID_SLOTS];
        for (slot, relayer) in leg.iter_mut().zip(relayers) {
            *slot = Some(*relayer);
        }
        leg
    }

    fn margins_of(health: &RelayerHealth, relayer: &OffchainPublicKey) -> Vec<f64> {
        health
            .relayers
            .get(relayer)
            .map(|history| history.races.iter().map(|race| race.margin).collect())
            .unwrap_or_default()
    }

    fn open_races_of(health: &RelayerHealth, relayer: &OffchainPublicKey) -> usize {
        health.relayers.get(relayer).map_or(0, |history| history.open.len())
    }

    fn ago(by: Duration) -> anyhow::Result<Instant> {
        Instant::now().checked_sub(by).context("monotonic clock too young")
    }

    fn settled_since(health: &RelayerHealth, relayer: OffchainPublicKey, at: Instant, margin: Duration) {
        for _ in 0..MIN_RACES {
            health.record(
                relayer,
                Race {
                    at,
                    margin: margin.as_secs_f64(),
                    winning_round_trip: ROUND_TRIP.as_secs_f64(),
                },
            );
        }
    }

    fn backdate_open(health: &RelayerHealth, relayer: OffchainPublicKey, at: Instant) {
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history.open.values_mut().for_each(|race| race.at = at);
        }
    }

    /// Each relayer's health after one flush, `1.0` for one never reported below it.
    fn health_after_flush(health: &RelayerHealth, relayers: &[OffchainPublicKey]) -> Vec<f64> {
        health.refresh(4);
        relayers
            .iter()
            .map(|relayer| health.published.get(relayer).map_or(1.0, |health| *health))
            .collect()
    }

    /// Backdates every suspicion past `VERDICT_CONFIRMATION`, as the flush after it would find it.
    fn let_suspicions_stand(health: &RelayerHealth) {
        for mut suspicion in health.suspected.iter_mut() {
            suspicion.value_mut().1 = Instant::now()
                .checked_sub(VERDICT_CONFIRMATION + Duration::from_millis(1))
                .expect("monotonic clock too young");
        }
    }

    /// The relayers judged dead by two flushes `VERDICT_CONFIRMATION` apart: one that still delivers over
    /// its other hop is only suspected at the first.
    fn judged_dead_by_the_second_flush(health: &RelayerHealth) -> Vec<OffchainPublicKey> {
        let mut judged = judged_dead(&health.refresh(4));
        let_suspicions_stand(health);
        judged.extend(judged_dead(&health.refresh(4)));
        judged
    }

    fn judged_dead(changes: &[(OffchainPublicKey, f64, f64)]) -> Vec<OffchainPublicKey> {
        changes
            .iter()
            .filter(|(_, previous, current)| *current == 0.0 && *previous > 0.0)
            .map(|(relayer, ..)| *relayer)
            .collect()
    }

    fn pending_to(relayers: &[OffchainPublicKey], partner: Option<HoprSurbId>, pair_index: usize) -> PendingSurb {
        PendingSurb {
            exit_tag: 0,
            paths: ForwardAndReturnPath {
                forward: [0; PATH_ID_SLOTS],
                reply: [0; PATH_ID_SLOTS],
            },
            pseudonym: *SESSION,
            return_relayers: leg(relayers),
            minted_at: Instant::now(),
            partner,
            pair_index,
            partner_replied: None,
        }
    }

    static SESSION: std::sync::LazyLock<HoprPseudonym> = std::sync::LazyLock::new(HoprPseudonym::random);

    /// A relayer judged dead long enough ago for the verdict to be confirmed (see `VERDICT_CONFIRMATION`),
    /// the way most tests here want it: the verdict itself is not what they test.
    fn judge_dead(health: &RelayerHealth, relayer: OffchainPublicKey) {
        // `mark_dead` and then `confirm_verdicts`: reached now, so that the SURBs a test minted before are stock
        // and no news about it, and old enough to be confirmed.
        health.mark_dead(relayer);
        health.dead_since.insert(
            relayer,
            Instant::now()
                .checked_sub(VERDICT_CONFIRMATION + Duration::from_millis(1))
                .expect("monotonic clock too young"),
        );
        health.confirmed.insert(relayer);
    }

    /// Backdates every standing verdict past `VERDICT_CONFIRMATION` and confirms it, as the flush after
    /// it would find it.
    fn confirm_verdicts(health: &RelayerHealth) {
        for mut since in health.dead_since.iter_mut() {
            *since.value_mut() = Instant::now()
                .checked_sub(VERDICT_CONFIRMATION + Duration::from_millis(1))
                .expect("monotonic clock too young");
        }
        for relayer in health.dead.iter() {
            health.confirmed.insert(*relayer);
        }
    }

    /// Opens `count` races on `relayer` at `since`, each on a leg it is the first relayer of.
    fn open_since(health: &RelayerHealth, relayer: OffchainPublicKey, count: u8, since: Instant) {
        for seed in 1..=count {
            let mut history = health.relayers.entry(relayer).or_default();
            history.open.insert(
                surb_id(seed),
                Race {
                    at: since,
                    margin: 0.0,
                    winning_round_trip: ROUND_TRIP.as_secs_f64(),
                },
            );
            history.open_legs.insert(surb_id(seed), (leg(&[relayer]), 0));
        }
    }

    /// [`open_since`] with the replies out from `exit`.
    fn open_since_from(health: &RelayerHealth, exit: u32, relayer: OffchainPublicKey, count: u8, since: Instant) {
        open_since(health, relayer, count, since);
        let mut history = health.relayers.entry(relayer).or_default();
        for seed in 1..=count {
            history.open_exits.insert(surb_id(seed), exit);
        }
    }

    #[test]
    fn a_relayer_losing_its_races_by_seconds_should_lose_its_weight() {
        let health = RelayerHealth::default();
        let [fast, also_fast, stalled] = [(); 3].map(|_| key());
        for i in 0..40 {
            let (winner, loser) = if i % 2 == 0 {
                (fast, also_fast)
            } else {
                (also_fast, fast)
            };
            health.record_race(&leg(&[loser]), surb_id(0), &leg(&[winner]), ROUND_TRIP, jitter(i));
            health.record_race(
                &leg(&[stalled]),
                surb_id(0),
                &leg(&[winner]),
                ROUND_TRIP,
                Duration::from_secs(3) + jitter(i),
            );
        }

        let factors = health_after_flush(&health, &[fast, also_fast, stalled]);
        assert_eq!(
            &[1.0, 1.0],
            &factors[..2],
            "trading wins by milliseconds is not a stall"
        );
        assert!(
            factors[2] < 0.1,
            "a relayer fifteen round-trips late must lose its weight, got {}",
            factors[2]
        );
    }

    /// The relayers both legs share see the same delay, so the race blames only the ones that differ.
    #[test]
    fn a_stalled_middle_relayer_should_take_the_blame_not_its_neighbours() {
        let health = RelayerHealth::default();
        let [entry, stalled, healthy, exit, other_entry, other_exit] = [(); 6].map(|_| key());
        for i in 0..40 {
            if i % 2 == 0 {
                health.record_race(
                    &leg(&[entry, stalled, exit]),
                    surb_id(0),
                    &leg(&[entry, healthy, exit]),
                    ROUND_TRIP,
                    Duration::from_secs(3) + jitter(i),
                );
            } else {
                health.record_race(
                    &leg(&[other_entry, healthy, other_exit]),
                    surb_id(0),
                    &leg(&[entry, healthy, exit]),
                    ROUND_TRIP,
                    jitter(i),
                );
            }
        }

        let factors = health_after_flush(&health, &[stalled, entry, healthy, exit, other_entry, other_exit]);
        assert!(
            factors[0] < 0.1,
            "the stalled relayer must lose its weight, got {}",
            factors[0]
        );
        assert_eq!(&[1.0; 5], &factors[1..], "its neighbours on that path are not to blame");
    }

    #[test]
    fn a_relayer_lagging_by_less_than_a_round_trip_should_keep_its_weight() {
        let health = RelayerHealth::default();
        let [near, far] = [(); 2].map(|_| key());
        for i in 0..40 {
            health.record_race(
                &leg(&[far]),
                surb_id(0),
                &leg(&[near]),
                ROUND_TRIP,
                Duration::from_millis(150) + jitter(i) / 10,
            );
        }

        assert_eq!(vec![1.0, 1.0], health_after_flush(&health, &[near, far]));
    }

    #[test]
    fn a_relayer_with_too_few_races_should_stay_neutral() {
        let health = RelayerHealth::default();
        let [fast, young] = [(); 2].map(|_| key());
        for _ in 1..MIN_RACES {
            health.record_race(
                &leg(&[young]),
                surb_id(0),
                &leg(&[fast]),
                ROUND_TRIP,
                Duration::from_secs(3),
            );
        }

        assert_eq!(vec![1.0, 1.0], health_after_flush(&health, &[fast, young]));
    }

    #[test]
    fn a_recovered_relayer_should_regain_its_weight_once_its_late_races_are_forgotten() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [fast, recovered] = [(); 2].map(|_| key());
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .context("monotonic clock younger than a minute")?;
        for i in 0..20 {
            health.record(
                recovered,
                Race {
                    at: long_ago,
                    margin: 3.0 + jitter(i).as_secs_f64(),
                    winning_round_trip: ROUND_TRIP.as_secs_f64(),
                },
            );
        }
        assert!(
            health_after_flush(&health, &[fast, recovered])[1] < 0.1,
            "precondition: judged stalled"
        );

        for i in 0..20 {
            let (later, earlier) = if i % 2 == 0 {
                (fast, recovered)
            } else {
                (recovered, fast)
            };
            health.record_race(&leg(&[later]), surb_id(0), &leg(&[earlier]), ROUND_TRIP, jitter(i));
        }
        assert_eq!(vec![1.0, 1.0], health_after_flush(&health, &[fast, recovered]));
        Ok(())
    }

    /// A reply still out while its partner's is home has lost by at least that long already, so a
    /// stall shows before the held replies finally arrive.
    #[test]
    fn a_reply_still_out_should_count_as_lost_by_at_least_its_wait() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [fast, also_fast, stalled] = [(); 3].map(|_| key());
        for i in 0..20 {
            health.record_race(&leg(&[also_fast]), surb_id(0), &leg(&[fast]), ROUND_TRIP, jitter(i));
        }
        health.record_race(&leg(&[stalled]), surb_id(0), &leg(&[fast]), ROUND_TRIP, jitter(0));
        let partners_home = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .context("monotonic clock younger than two seconds")?;
        open_since(&health, stalled, 5, partners_home);

        let factors = health_after_flush(&health, &[fast, also_fast, stalled]);
        assert_eq!(&[1.0, 1.0], &factors[..2]);
        assert!(
            factors[2] < 0.2,
            "replies two seconds overdue must cost the relayer its weight, got {}",
            factors[2]
        );
        Ok(())
    }

    #[test]
    fn a_relayer_whose_replies_stop_coming_home_should_be_judged_dead_everywhere() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [entry, black_hole, exit, healthy] = [(); 4].map(|_| key());
        settled_since(&health, black_hole, ago(Duration::from_secs(10))?, jitter(0));
        for seed in 1..=MIN_RACES as u8 {
            health.open_race(
                &leg(&[entry, black_hole, exit]),
                surb_id(seed),
                &leg(&[entry, healthy, exit]),
                ROUND_TRIP,
            );
        }
        backdate_open(&health, black_hole, ago(ROUND_TRIP * 2)?);
        // The partners came home, through `healthy`: the network is delivering.
        health.record_reply();

        assert_eq!(vec![black_hole], judged_dead(&health.refresh(4)));
        assert!(health.is_dead(&black_hole));
        assert_eq!(
            0,
            open_races_of(&health, &entry),
            "relayers on both legs are not to blame"
        );
        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "only new verdicts are reported"
        );
        Ok(())
    }

    /// A relayer with `count` replies overdue through it, the network delivering through `healthy`.
    fn black_hole_candidate(count: u8) -> (RelayerHealth, OffchainPublicKey) {
        let health = RelayerHealth::default();
        let [entry, black_hole, exit, healthy] = [(); 4].map(|_| key());
        settled_since(
            &health,
            black_hole,
            ago(Duration::from_secs(10)).expect("clock"),
            jitter(0),
        );
        for seed in 1..=count {
            health.open_race_to(
                exit_tag(&exit),
                &leg(&[entry, black_hole, exit]),
                surb_id(seed),
                &leg(&[entry, healthy, exit]),
                ROUND_TRIP,
            );
        }
        backdate_open(&health, black_hole, ago(ROUND_TRIP * 2).expect("clock"));
        health.record_reply();
        (health, black_hole)
    }

    /// The Exit the open replies of `relayer` are out from.
    fn exit_of(health: &RelayerHealth, relayer: &OffchainPublicKey) -> u32 {
        *health
            .relayers
            .get(relayer)
            .expect("the relayer has a history")
            .open_exits
            .values()
            .next()
            .expect("an open reply with a known Exit")
    }

    /// Judges the `relayers` for the Exit their open replies are out from.
    fn forward_judged(health: &RelayerHealth, relayers: &[OffchainPublicKey]) {
        *health.forward_judged.write() = relayers
            .iter()
            .map(|relayer| (exit_of(health, relayer), *relayer))
            .collect();
    }

    /// A verdict for one Exit does not lower the threshold for the same relayer on a leg to another.
    #[test]
    fn a_forward_verdict_for_one_exit_should_not_lower_the_threshold_on_a_leg_to_another() {
        let (health, relayer) = black_hole_candidate(1);
        let exit_a = exit_of(&health, &relayer);
        let exit_b = exit_tag(&key());
        *health.forward_judged.write() = [(exit_b, relayer)].into_iter().collect();
        assert!(judged_dead(&health.refresh(4)).is_empty(), "judged for another Exit");
        *health.forward_judged.write() = [(exit_a, relayer)].into_iter().collect();
        assert_eq!(
            vec![relayer],
            judged_dead(&health.refresh(4)),
            "judged for its own Exit"
        );
    }

    /// A forward verdict makes one overdue reply enough, then the usual confirmation applies.
    #[test]
    fn a_forward_judged_relayer_should_be_judged_on_one_overdue_reply() -> anyhow::Result<()> {
        let (health, relayer) = black_hole_candidate(1);
        forward_judged(&health, &[relayer]);
        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        assert!(
            !health.is_confirmed_dead(&relayer),
            "confirmed only after VERDICT_CONFIRMATION"
        );
        // A flush VERDICT_CONFIRMATION later, the forward verdict still active: that refresh confirms it
        for mut since in health.dead_since.iter_mut() {
            *since.value_mut() = ago(VERDICT_CONFIRMATION + Duration::from_millis(1))?;
        }
        health.refresh(4);
        assert!(health.dead.contains(&relayer) && health.confirmed.contains(&relayer));
        Ok(())
    }

    #[test]
    fn one_overdue_reply_should_judge_nobody_without_a_forward_verdict() {
        let (health, _) = black_hole_candidate(1);
        assert!(judged_dead(&health.refresh(4)).is_empty());
    }

    /// Once the forward verdict has lapsed the reply rule needs its three replies again: a verdict on fewer, not
    /// yet confirmed, is withdrawn.
    #[test]
    fn the_reply_threshold_should_be_back_after_the_forward_verdict_lapses() {
        for (count, stands) in [(1, false), (2, false), (MIN_RACES as u8, true)] {
            let (health, relayer) = black_hole_candidate(count);
            forward_judged(&health, &[relayer]);
            assert_eq!(vec![relayer], judged_dead(&health.refresh(4)), "{count} overdue");
            forward_judged(&health, &[]);
            health.refresh(4);
            assert_eq!(
                stands,
                health.is_known_dead(&relayer),
                "{count} overdue, after the lapse"
            );
        }
    }

    /// The flush lifts a forward verdict past its TTL before the reply rule reads it, so only an active one
    /// makes one overdue reply enough.
    #[tokio::test]
    async fn an_expired_forward_verdict_should_not_lower_the_reply_threshold() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let [relayer] = peers[..] else {
            anyhow::bail!("one peer asked for");
        };
        graph.add_edge(&me, &relayer)?;
        for (age, judged) in [(Duration::from_secs(1), true), (Duration::from_secs(31), false)] {
            let registry = SurbRoundTripRegistry::default().with_forward_receipts(true);
            let health = registry.relayer_health();
            settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
            let exit = key();
            open_since_from(&health, exit_tag(&exit), relayer, 1, ago(Duration::from_secs(5))?);
            health.record_reply();
            registry
                .forward()
                .context("forward receipts on")?
                .judge_at(exit, relayer, ago(age)?);
            refresh_relayer_health(&registry, &graph, 4, 1.0, |_, _| Cover::Unknown, || async {}).await;
            assert_eq!(judged, health.is_known_dead(&relayer), "a forward verdict {age:?} old");
        }
        Ok(())
    }

    /// Opens one overdue race per leg, each against a home leg through `healthy` alone.
    fn overdue_legs(health: &RelayerHealth, legs: &[&[OffchainPublicKey]], first_seed: u8, healthy: OffchainPublicKey) {
        for (i, relayers) in legs.iter().enumerate() {
            health.open_race(
                &leg(relayers),
                surb_id(first_seed + i as u8),
                &leg(&[healthy]),
                ROUND_TRIP,
            );
        }
    }

    fn backdate_all_open(health: &RelayerHealth, at: Instant) {
        for mut history in health.relayers.iter_mut() {
            history.open.values_mut().for_each(|race| race.at = at);
        }
    }

    fn sorted(mut relayers: Vec<OffchainPublicKey>) -> Vec<OffchainPublicKey> {
        relayers.sort_by_key(|relayer| relayer.to_string());
        relayers
    }

    /// The relayers on legs through a dead one collect its overdue replies. One that sat on three of
    /// them would be a black hole of its own; the dead one, on all of them, explains its lateness.
    #[test]
    fn a_relayer_on_the_legs_of_a_dead_one_should_not_be_judged_dead_with_it() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [dead, innocent, other, healthy] = [(); 4].map(|_| key());
        let [l1, l2, l3, l4] = [(); 4].map(|_| key());
        settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
        overdue_legs(
            &health,
            &[
                &[innocent, dead, l1],
                &[innocent, dead, l2],
                &[innocent, dead, l3],
                &[other, dead, l4],
            ],
            1,
            healthy,
        );
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();

        assert_eq!(vec![dead], judged_dead(&health.refresh(4)));
        assert!(
            !health.is_dead(&innocent),
            "three overdue replies, all on legs through the dead one"
        );
        Ok(())
    }

    /// A relayer the replier can no longer reach still delivers where it follows another relayer, and
    /// every reply sent to it directly is lost. Measured on a cluster with that link cut: the relayer was
    /// never a suspect, and the one behind it on those legs, with nothing else to its name, was judged
    /// dead in its place and stayed out for 90 s.
    #[test]
    fn a_relayer_cut_off_from_the_replier_should_be_judged_not_the_relayer_behind_it() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [cut, behind, ahead, healthy] = [(); 4].map(|_| key());
        settled_since(&health, cut, ago(Duration::from_secs(10))?, jitter(0));
        let cut_off: &[OffchainPublicKey] = &[cut, behind];
        overdue_legs(&health, &[cut_off; MIN_RACES_OVER_ONE_HOP], 1, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        // It still delivers as a second relayer: a reply over `ahead -> cut` after those fell due.
        health.note_home(&leg(&[ahead, cut]), Instant::now());

        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "delivering over its other hop, it is only suspected at the first flush"
        );
        assert!(
            health.published.iter().all(|health| *health > 0.0),
            "and the planner is not told to steer around it"
        );
        let_suspicions_stand(&health);
        assert_eq!(vec![cut], judged_dead(&health.refresh(4)));
        assert!(
            health.is_confirmed_dead(&cut),
            "the second flush is the second look: its stock is written off now"
        );
        assert!(
            !health.is_dead(&behind),
            "its overdue replies are all on legs through the one cut off"
        );

        // The verdict is about the hop from the replier. Another reply behind `ahead` is what the relayer
        // was doing all along and does not lift it; one that the replier got through to it does.
        health.revive_by_reply(&leg(&[ahead, cut]), Instant::now());
        assert!(health.is_dead(&cut), "a reply over a hop that always worked is no news");
        health.revive_by_reply(&leg(&[cut, behind]), Instant::now());
        assert!(
            !health.is_dead(&cut),
            "a reply over the hop the verdict is about lifts it"
        );
        Ok(())
    }

    /// In a pair, the relayer cut off from the replier is often on both legs: first on the one that is
    /// out, behind another relayer on the one that is home. It is the same relayer over two hops, and
    /// the race is about the one the reply is out on.
    #[test]
    fn a_relayer_on_both_legs_over_different_hops_should_still_race() {
        let health = RelayerHealth::default();
        let [cut, behind, ahead] = [(); 3].map(|_| key());

        health.open_race(&leg(&[cut, behind]), surb_id(1), &leg(&[ahead, cut]), ROUND_TRIP);
        assert_eq!(
            1,
            open_races_of(&health, &cut),
            "out as the first relayer, home as the second"
        );
        assert_eq!(1, open_races_of(&health, &behind));

        health.open_race(&leg(&[cut, behind]), surb_id(2), &leg(&[cut, ahead]), ROUND_TRIP);
        assert_eq!(
            1,
            open_races_of(&health, &cut),
            "first on both legs: the same hop, it cancels out"
        );
        assert_eq!(2, open_races_of(&health, &behind));

        let [relayer, one, another] = [(); 3].map(|_| key());
        health.open_race(&leg(&[one, relayer]), surb_id(3), &leg(&[another, relayer]), ROUND_TRIP);
        assert_eq!(
            0,
            open_races_of(&health, &relayer),
            "behind another relayer on both legs: the same hop, whichever relayer that is"
        );
        assert_eq!(1, open_races_of(&health, &one));
    }

    /// A path used for the first time is late, and over one hop only what travels it answers its
    /// replies. Measured on a cluster: 129 of 136 such verdicts on healthy relayers were gone a flush later.
    #[test]
    fn a_relayer_suspected_over_one_hop_should_be_cleared_by_a_reply_over_it_before_the_next_flush()
    -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, behind, other, healthy] = [(); 4].map(|_| key());
        settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        settled_since(&health, behind, ago(Duration::from_secs(10))?, jitter(0));
        let late: &[OffchainPublicKey] = &[relayer, behind];
        overdue_legs(&health, &[late; MIN_RACES_OVER_ONE_HOP], 1, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        // Both deliver behind another relayer: what is late is what the replier hands to the first.
        health.note_home(&leg(&[other, relayer]), Instant::now());
        health.note_home(&leg(&[other, behind]), Instant::now());

        assert!(judged_dead(&health.refresh(4)).is_empty());
        assert!(
            health.suspected.contains_key(&relayer),
            "suspected over the hop from the replier"
        );
        assert!(
            health.published.iter().all(|health| *health > 0.0),
            "no relayer is published as dead for a suspicion"
        );

        // The late replies come home, as those of a path used for the first time do.
        health.note_home(&leg(&[relayer, behind]), Instant::now());
        let_suspicions_stand(&health);
        assert!(judged_dead(&health.refresh(4)).is_empty());
        assert!(!health.is_dead(&relayer));
        assert!(health.suspected.is_empty(), "a suspicion that did not stand is dropped");
        Ok(())
    }

    /// The last reply over a hop is remembered only while a race can still be open that it would answer.
    #[test]
    fn a_reply_older_than_any_open_race_should_be_forgotten() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, ahead] = [(); 2].map(|_| key());
        settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        health.note_home(&leg(&[ahead, relayer]), Instant::now());
        health
            .relayers
            .get_mut(&relayer)
            .expect("has races")
            .last_home
            .insert(Hop::FromReplier, ago(PENDING_SURB_TTL + Duration::from_secs(1))?);

        health.refresh(4);

        let history = health.relayers.get(&relayer).expect("still racing");
        assert_eq!(
            vec![Hop::FromRelayer],
            history.last_home.keys().copied().collect::<Vec<_>>(),
            "the hop used a minute ago is forgotten, the one used now is kept"
        );
        Ok(())
    }

    /// The second flush is the second look only if the hop stayed silent in between. A reply over it
    /// since the relayer was first suspected means that what is overdue now fell due after it: that is
    /// a new suspicion, with a flush of its own to stand for.
    #[test]
    fn a_reply_over_the_suspected_hop_should_start_the_suspicion_over() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, behind, other, healthy] = [(); 4].map(|_| key());
        settled_since(&health, relayer, ago(Duration::from_secs(20))?, jitter(0));
        settled_since(&health, behind, ago(Duration::from_secs(20))?, jitter(0));
        let late: &[OffchainPublicKey] = &[relayer, behind];
        overdue_legs(&health, &[late; MIN_RACES_OVER_ONE_HOP], 1, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        health.note_home(&leg(&[other, relayer]), Instant::now());
        health.note_home(&leg(&[other, behind]), Instant::now());
        // Suspected ten seconds ago, and a reply came home over the hop two seconds later: before the
        // replies now overdue fell due, so it answers none of them.
        health
            .suspected
            .insert(relayer, (Hop::FromReplier, ago(Duration::from_secs(10))?));
        health
            .relayers
            .get_mut(&relayer)
            .expect("has races")
            .last_home
            .insert(Hop::FromReplier, ago(Duration::from_secs(8))?);

        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "ten seconds, but not ten seconds of silence over the hop"
        );
        assert!(health.suspected.contains_key(&relayer), "suspected anew");

        let_suspicions_stand(&health);
        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// A suspicion over one hop is not one over the other: a relayer suspected over the hop from the replier
    /// whose other hop is the one overdue now is suspected anew, with a flush of its own to stand for.
    #[test]
    fn a_suspicion_over_the_other_hop_should_have_a_flush_of_its_own_to_stand() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, behind, other, healthy] = [(); 4].map(|_| key());
        settled_since(&health, relayer, ago(Duration::from_secs(20))?, jitter(0));
        settled_since(&health, behind, ago(Duration::from_secs(20))?, jitter(0));
        settled_since(&health, other, ago(Duration::from_secs(20))?, jitter(0));
        // First flush: overdue on the legs where the relayer is first, delivering behind another relayer.
        let first: &[OffchainPublicKey] = &[relayer, behind];
        overdue_legs(&health, &[first; MIN_RACES_OVER_ONE_HOP], 1, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        health.note_home(&leg(&[other, relayer]), Instant::now());
        health.note_home(&leg(&[other, behind]), Instant::now());
        assert!(judged_dead(&health.refresh(4)).is_empty());
        assert_eq!(Some(Hop::FromReplier), health.suspected.get(&relayer).map(|s| s.0));

        // The hop from the replier delivers and answers those. Now the replies overdue are on legs where it
        // is behind another relayer, and its last reply from a relayer is older than the first suspicion.
        health.note_home(&leg(&[relayer, behind]), Instant::now());
        let second: &[OffchainPublicKey] = &[other, relayer];
        overdue_legs(&health, &[second; MIN_RACES_OVER_ONE_HOP], 20, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health
            .relayers
            .get_mut(&relayer)
            .expect("has races")
            .last_home
            .insert(Hop::FromRelayer, ago(Duration::from_secs(30))?);

        let_suspicions_stand(&health);
        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "the first suspicion stood, but it was over the other hop"
        );
        assert_eq!(Some(Hop::FromRelayer), health.suspected.get(&relayer).map(|s| s.0));

        let_suspicions_stand(&health);
        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        assert_eq!(Some(Hop::FromRelayer), health.dead_over.get(&relayer).map(|hop| *hop));
        Ok(())
    }

    /// What answers an overdue reply is a reply over the same hop: handed to the relayer by the replier
    /// if that one was, by another relayer if it was. A reply that reached it the other way says nothing
    /// about the hop the overdue one is out on.
    #[test]
    fn an_overdue_reply_should_be_answered_only_by_a_reply_over_the_same_hop() -> anyhow::Result<()> {
        let [first, second, other, healthy] = [(); 4].map(|_| key());
        let judged_after = |answers: &[&[OffchainPublicKey]]| -> anyhow::Result<Vec<OffchainPublicKey>> {
            let health = RelayerHealth::default();
            settled_since(&health, first, ago(Duration::from_secs(10))?, jitter(0));
            settled_since(&health, second, ago(Duration::from_secs(10))?, jitter(0));
            let overdue: &[OffchainPublicKey] = &[first, second];
            overdue_legs(&health, &[overdue; MIN_RACES_OVER_ONE_HOP], 1, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();
            for answer in answers {
                health.note_home(&leg(answer), Instant::now());
            }
            Ok(judged_dead_by_the_second_flush(&health))
        };

        assert!(
            judged_after(&[&[first, second]])?.is_empty(),
            "a reply over the same leg answers both relayers"
        );
        assert!(
            judged_after(&[&[first, other], &[other, second]])?.is_empty(),
            "one from the replier, the other from another relayer, as on the overdue legs: both are answered"
        );
        assert_eq!(
            vec![first],
            judged_after(&[&[other, first], &[other, second]])?,
            "the first one delivers behind another relayer only: what the replier hands it is what is lost"
        );
        assert_eq!(
            vec![second],
            judged_after(&[&[first, other], &[second, other]])?,
            "the second one delivers as a first relayer only: what a relayer hands it is what is lost"
        );
        assert_eq!(
            vec![first],
            judged_after(&[&[other, second]])?,
            "with nothing home through the first one at all, it explains the replies overdue behind it"
        );
        Ok(())
    }

    /// A relayer with replies overdue over both its hops is not delivering over the other one, whatever
    /// came home over either before they fell due: it is judged as a whole, at the first flush.
    #[test]
    fn a_relayer_overdue_over_both_hops_should_be_judged_as_a_whole() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, ahead, behind, healthy] = [(); 4].map(|_| key());
        settled_since(
            &health,
            relayer,
            ago(Duration::from_secs(60))?,
            Duration::from_millis(500),
        );
        // Replies the replier handed it, out for three seconds, and one a relayer did, out for two: together
        // as many as would do over one hop.
        let from_the_replier: &[OffchainPublicKey] = &[relayer, behind];
        overdue_legs(&health, &[from_the_replier; MIN_RACES_OVER_ONE_HOP - 1], 1, healthy);
        backdate_all_open(&health, ago(Duration::from_secs(3))?);
        let from_a_relayer = MIN_RACES_OVER_ONE_HOP as u8;
        overdue_legs(&health, &[&[ahead, relayer]], from_a_relayer, healthy);
        for mut history in health.relayers.iter_mut() {
            if let Some(race) = history.open.get_mut(&surb_id(from_a_relayer)) {
                race.at = ago(Duration::from_secs(2))?;
            }
        }
        health.record_reply();
        // It delivered over both hops after the first of them went out, and before any of them fell due.
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history
                .last_home
                .insert(Hop::FromReplier, ago(Duration::from_millis(2800))?);
            history
                .last_home
                .insert(Hop::FromRelayer, ago(Duration::from_millis(2900))?);
        }
        // The other two are answered: they deliver over the hops their replies are out on.
        health.note_home(&leg(&[ahead, healthy]), Instant::now());
        health.note_home(&leg(&[healthy, behind]), Instant::now());

        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        assert!(health.suspected.is_empty(), "judged, not suspected over one hop");
        assert!(
            !health.dead_over.contains_key(&relayer),
            "any reply through it lifts the verdict"
        );
        Ok(())
    }

    /// As a whole a relayer is judged on the replies that nothing through it has come home after, over
    /// either hop. Two lost over one hop and one over the other do not add up to a verdict on a relayer
    /// that delivered in between.
    #[test]
    fn overdue_replies_over_both_hops_should_be_answered_by_a_reply_over_either() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, ahead, behind, healthy] = [(); 4].map(|_| key());
        settled_since(
            &health,
            relayer,
            ago(Duration::from_secs(60))?,
            Duration::from_millis(500),
        );
        // Two replies the replier handed it, out for ten seconds, and one a relayer did, out for two.
        overdue_legs(&health, &[&[relayer, behind], &[relayer, behind]], 1, healthy);
        backdate_all_open(&health, ago(Duration::from_secs(10))?);
        overdue_legs(&health, &[&[ahead, relayer]], 3, healthy);
        for mut history in health.relayers.iter_mut() {
            if let Some(race) = history.open.get_mut(&surb_id(3)) {
                race.at = ago(Duration::from_secs(2))?;
            }
        }
        health.record_reply();
        // In between it handed on a reply from a relayer: after the first two fell due, before the third.
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history.last_home.insert(Hop::FromRelayer, ago(Duration::from_secs(5))?);
        }
        // The other two are answered: they deliver over the hops their replies are out on.
        health.note_home(&leg(&[ahead, healthy]), Instant::now());
        health.note_home(&leg(&[healthy, behind]), Instant::now());

        assert!(
            judged_dead_by_the_second_flush(&health).is_empty(),
            "one reply unanswered, not three"
        );
        assert!(health.suspected.is_empty());
        Ok(())
    }

    /// A relayer that delivers over its other hop is alive, and a few replies lost over this one may be
    /// lost at random: it takes [`MIN_RACES_OVER_ONE_HOP`] of them to suspect it, where [`MIN_RACES`] do
    /// for one that delivers nothing.
    #[test]
    fn a_relayer_delivering_over_its_other_hop_should_take_more_overdue_replies_to_be_suspected() -> anyhow::Result<()>
    {
        let [relayer, behind, other, healthy] = [(); 4].map(|_| key());
        let judged_with = |overdue: usize, delivers_behind_another: bool| -> anyhow::Result<Vec<OffchainPublicKey>> {
            let health = RelayerHealth::default();
            settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
            settled_since(&health, behind, ago(Duration::from_secs(10))?, jitter(0));
            let late: &[OffchainPublicKey] = &[relayer, behind];
            overdue_legs(&health, &vec![late; overdue], 1, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();
            health.note_home(&leg(&[other, behind]), Instant::now());
            if delivers_behind_another {
                health.note_home(&leg(&[other, relayer]), Instant::now());
            }
            let judged = judged_dead(&health.refresh(4));
            assert_eq!(
                delivers_behind_another && overdue >= MIN_RACES_OVER_ONE_HOP,
                health.suspected.contains_key(&relayer),
                "suspected over one hop only from {MIN_RACES_OVER_ONE_HOP} overdue replies on ({overdue})"
            );
            let_suspicions_stand(&health);
            Ok(judged.into_iter().chain(judged_dead(&health.refresh(4))).collect())
        };

        assert!(judged_with(MIN_RACES_OVER_ONE_HOP - 1, true)?.is_empty());
        assert_eq!(vec![relayer], judged_with(MIN_RACES_OVER_ONE_HOP, true)?);
        assert_eq!(
            vec![relayer],
            judged_with(MIN_RACES, false)?,
            "delivering nothing, it is judged as a whole"
        );
        Ok(())
    }

    /// The bar for a relayer that delivers over its other hop holds after another suspect has explained
    /// some of its overdue replies: what is left must still be [`MIN_RACES_OVER_ONE_HOP`] of them.
    #[test]
    fn a_relayer_delivering_over_its_other_hop_should_keep_its_bar_after_a_dead_one_explains_replies()
    -> anyhow::Result<()> {
        let [dead, behind, helper, ahead, healthy] = [(); 5].map(|_| key());
        let health = RelayerHealth::default();
        for relayer in [dead, behind, helper, ahead] {
            settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        }
        // Nothing is home through `dead`; one of its overdue replies is on a leg with `behind`.
        let through_helper: &[OffchainPublicKey] = &[dead, helper];
        overdue_legs(&health, &[through_helper; MIN_RACES], 1, healthy);
        overdue_legs(&health, &[&[dead, behind]], 10, healthy);
        // `behind` has that reply and MIN_RACES_OVER_ONE_HOP - 1 more, behind a relayer that delivers.
        let behind_ahead: &[OffchainPublicKey] = &[ahead, behind];
        overdue_legs(&health, &[behind_ahead; MIN_RACES_OVER_ONE_HOP - 1], 20, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        health.note_home(&leg(&[healthy, helper]), Instant::now());
        health.note_home(&leg(&[ahead, healthy]), Instant::now());
        health.note_home(&leg(&[behind, healthy]), Instant::now());

        assert_eq!(vec![dead], judged_dead_by_the_second_flush(&health));
        assert!(health.suspected.is_empty(), "`behind` is not even suspected");
        Ok(())
    }

    /// Replies lost at random behind different relayers are not three replies lost over one hop:
    /// the next reply a relayer hands on from any relayer answers them. With one hop per relayer
    /// before it they stayed unanswered until that very relayer came up again, and three of them
    /// were a verdict: simulated with replies lost at random and every relayer healthy, 124 wipes
    /// in five hours against 4 (see [`Hop`]).
    #[test]
    fn replies_lost_behind_different_relayers_should_be_answered_by_a_reply_behind_any_relayer() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, one, two, three, fourth, healthy] = [(); 6].map(|_| key());
        for settled in [relayer, one, two, three] {
            settled_since(&health, settled, ago(Duration::from_secs(10))?, jitter(0));
        }
        overdue_legs(
            &health,
            &[&[one, relayer], &[two, relayer], &[three, relayer]],
            1,
            healthy,
        );
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();
        // Each of the three ahead delivers to another relayer, and the relayer hands on what a fourth gives it.
        for ahead in [one, two, three] {
            health.note_home(&leg(&[ahead, healthy]), Instant::now());
        }
        health.note_home(&leg(&[fourth, relayer]), Instant::now());

        assert!(judged_dead_by_the_second_flush(&health).is_empty());
        assert!(health.suspected.is_empty(), "answered, so not even suspected");
        Ok(())
    }

    /// A dead relayer and the one that only ever follows it have the same replies overdue, and no reply
    /// can answer either. The one further up their legs is the one that explains both.
    #[test]
    fn of_two_relayers_with_the_same_overdue_replies_the_one_upstream_should_be_judged() -> anyhow::Result<()> {
        // By key the tie would go either way, so both orders of the two keys are tried.
        for swap in [false, true] {
            let health = RelayerHealth::default();
            let (mut dead, mut behind) = (key(), key());
            if (dead.to_string() < behind.to_string()) == swap {
                std::mem::swap(&mut dead, &mut behind);
            }
            let healthy = key();
            settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
            overdue_legs(
                &health,
                &[&[dead, behind], &[dead, behind], &[dead, behind]],
                1,
                healthy,
            );
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();

            assert_eq!(vec![dead], judged_dead(&health.refresh(4)), "swap = {swap}");
            assert!(!health.is_dead(&behind));
        }
        Ok(())
    }

    /// The relayer behind a dead one can have more of the same replies unanswered than the dead one,
    /// which delivered once more before it died and so has the earlier ones answered. Each of the two
    /// explains them all, and counting the unanswered ones took the relayer behind.
    #[test]
    fn a_relayer_with_fewer_unanswered_replies_should_be_judged_if_it_explains_as_many_from_further_up()
    -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [dead, behind, healthy] = [(); 3].map(|_| key());
        settled_since(&health, dead, ago(Duration::from_secs(60))?, jitter(0));
        settled_since(&health, behind, ago(Duration::from_secs(60))?, jitter(0));
        let on_both: &[OffchainPublicKey] = &[dead, behind];
        // Two replies out for twenty seconds, three for ten...
        overdue_legs(&health, &[on_both; 2], 1, healthy);
        backdate_all_open(&health, ago(Duration::from_secs(20))?);
        overdue_legs(&health, &[on_both; 3], 3, healthy);
        for mut history in health.relayers.iter_mut() {
            for seed in 3..6 {
                if let Some(race) = history.open.get_mut(&surb_id(seed)) {
                    race.at = ago(Duration::from_secs(10))?;
                }
            }
        }
        health.record_reply();
        // ...and in between the dead one handed on a reply from the replier, which answers its first two.
        health
            .relayers
            .get_mut(&dead)
            .expect("has races")
            .last_home
            .insert(Hop::FromReplier, ago(Duration::from_secs(15))?);

        assert_eq!(vec![dead], judged_dead_by_the_second_flush(&health));
        assert!(
            !health.is_dead(&behind),
            "five unanswered replies to three, all of them on legs through the dead one"
        );
        Ok(())
    }

    /// A reply can be no earlier than the slowest relayer on its leg lets it be. Measured on a cluster
    /// behind a relayer stalling for seconds: held to its own bar, the relayer behind it had three
    /// replies overdue that the stalling one did not, and was judged in its place.
    #[test]
    fn a_relayer_behind_a_slower_one_should_be_held_to_the_slower_ones_bar() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [slow, behind, healthy] = [(); 3].map(|_| key());
        settled_since(&health, slow, ago(Duration::from_secs(60))?, Duration::from_secs(5));
        settled_since(
            &health,
            behind,
            ago(Duration::from_secs(60))?,
            Duration::from_millis(100),
        );
        let on_both: &[OffchainPublicKey] = &[slow, behind];
        overdue_legs(&health, &[on_both; 3], 1, healthy);
        backdate_all_open(&health, ago(Duration::from_secs(2))?);
        health.record_reply();

        assert!(
            judged_dead_by_the_second_flush(&health).is_empty(),
            "two seconds is late for the relayer behind, not for a leg through one that takes five"
        );

        // Out for longer than the slow one takes, they are overdue for both, and it is the one further up.
        backdate_all_open(&health, ago(Duration::from_secs(20))?);
        health.record_reply();
        assert_eq!(vec![slow], judged_dead_by_the_second_flush(&health));
        assert!(!health.is_dead(&behind));
        Ok(())
    }

    /// A relayer that stalls passes one reply of a pair and holds the other, towards the relayer behind
    /// it. On both legs over the same hop, it holds no race on the held reply, and the relayer behind it
    /// is the only one with that reply unanswered. Measured on a cluster: 20 such replies, the healthy
    /// relayer judged and out for 80 s, the stalling one on every one of their legs.
    #[test]
    fn a_relayer_behind_a_stalling_one_should_not_be_judged_for_replies_the_stalling_one_held() -> anyhow::Result<()> {
        // By key the two would be ranked either way, so both orders of their keys are tried.
        for swap in [false, true] {
            let health = RelayerHealth::default();
            let (mut stalling, mut behind) = (key(), key());
            if (stalling.to_string() < behind.to_string()) == swap {
                std::mem::swap(&mut stalling, &mut behind);
            }
            let [ahead, elsewhere, healthy] = [(); 3].map(|_| key());
            for relayer in [stalling, behind, ahead] {
                settled_since(&health, relayer, ago(Duration::from_secs(60))?, jitter(0));
            }
            // Three replies held on their way to the relayer behind, their partners passed on elsewhere:
            // the stalling one is first on both legs, and holds no race on them.
            for seed in 1..4 {
                health.open_race(
                    &leg(&[stalling, behind]),
                    surb_id(seed),
                    &leg(&[stalling, elsewhere]),
                    ROUND_TRIP,
                );
            }
            assert!(
                !health
                    .relayers
                    .get(&stalling)
                    .is_some_and(|history| !history.open.is_empty()),
                "on both legs over the same hop: no race (swap = {swap})"
            );
            // Three more it held itself, reached over another relayer, which delivers otherwise.
            let reached_over_another: &[OffchainPublicKey] = &[ahead, stalling];
            overdue_legs(&health, &[reached_over_another; 3], 4, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();
            health
                .relayers
                .get_mut(&ahead)
                .expect("has races")
                .last_home
                .insert(Hop::FromReplier, Instant::now());

            assert_eq!(
                vec![stalling],
                judged_dead_by_the_second_flush(&health),
                "swap = {swap}"
            );
            assert!(
                !health.is_dead(&behind),
                "its three replies are on legs through the stalling one (swap = {swap})"
            );
        }
        Ok(())
    }

    /// Being on the leg of another's unanswered reply makes nobody a suspect: with nothing unanswered of
    /// its own, the relayer ahead explains nothing, and the one cut off from it is judged.
    #[test]
    fn a_relayer_with_nothing_unanswered_of_its_own_should_not_explain_the_one_behind_it() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [ahead, cut_off, elsewhere] = [(); 3].map(|_| key());
        for relayer in [ahead, cut_off] {
            settled_since(&health, relayer, ago(Duration::from_secs(60))?, jitter(0));
        }
        for seed in 1..4 {
            health.open_race(
                &leg(&[ahead, cut_off]),
                surb_id(seed),
                &leg(&[ahead, elsewhere]),
                ROUND_TRIP,
            );
        }
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();

        assert_eq!(vec![cut_off], judged_dead_by_the_second_flush(&health));
        assert!(!health.is_dead(&ahead));
        Ok(())
    }

    /// Two relayers on all of each other's overdue legs, each ahead of the other on some: the dead one
    /// and a healthy one cannot be told apart, and taking either is a guess. Measured on a cluster: the
    /// healthy one in 3 of 5 such ties, each time at the price of a wipe for nothing and a second one.
    #[test]
    fn two_relayers_the_overdue_replies_do_not_tell_apart_should_wait_for_a_reply_that_does() -> anyhow::Result<()> {
        // By key the two would be ranked either way, so both orders of their keys are tried.
        for swap in [false, true] {
            let health = RelayerHealth::default();
            let (mut dead, mut other) = (key(), key());
            if (dead.to_string() < other.to_string()) == swap {
                std::mem::swap(&mut dead, &mut other);
            }
            let [third, healthy] = [(); 2].map(|_| key());
            for relayer in [dead, other, third] {
                settled_since(&health, relayer, ago(Duration::from_secs(60))?, jitter(0));
            }
            let (ahead, behind): (&[OffchainPublicKey], &[OffchainPublicKey]) = (&[dead, other], &[other, dead]);
            overdue_legs(&health, &[ahead, ahead, behind, behind], 1, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();

            assert!(
                judged_dead_by_the_second_flush(&health).is_empty(),
                "four replies each, on the same legs, each ahead on two (swap = {swap})"
            );

            // One more reply goes missing, on a leg through the dead one alone.
            overdue_legs(&health, &[&[dead, third]], 5, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();
            assert_eq!(vec![dead], judged_dead_by_the_second_flush(&health), "swap = {swap}");
            assert!(!health.is_dead(&other));
            assert!(!health.is_dead(&third));
        }
        Ok(())
    }

    /// A tie sets nobody aside whose verdict already stands: it explains the other's replies as before.
    #[test]
    fn a_relayer_already_judged_should_keep_its_verdict_in_a_tie() -> anyhow::Result<()> {
        for swap in [false, true] {
            let health = RelayerHealth::default();
            let (mut dead, mut other) = (key(), key());
            if (dead.to_string() < other.to_string()) == swap {
                std::mem::swap(&mut dead, &mut other);
            }
            let healthy = key();
            for relayer in [dead, other] {
                settled_since(&health, relayer, ago(Duration::from_secs(60))?, jitter(0));
            }
            let (ahead, behind): (&[OffchainPublicKey], &[OffchainPublicKey]) = (&[dead, other], &[other, dead]);
            overdue_legs(&health, &[ahead, ahead, behind, behind], 1, healthy);
            backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
            health.record_reply();
            judge_dead(&health, dead);

            health.refresh(4);

            assert!(health.is_dead(&dead), "swap = {swap}");
            assert!(
                !health.is_on_probation(&dead),
                "its verdict did not lapse (swap = {swap})"
            );
            assert!(!health.is_dead(&other), "swap = {swap}");
        }
        Ok(())
    }

    /// Two relayers dead at once, on legs of their own: neither explains the other.
    #[test]
    fn two_relayers_dead_on_separate_legs_should_both_be_judged_dead() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [first, second, healthy] = [(); 3].map(|_| key());
        let [a1, a2, a3, a4, b1, b2, b3] = [(); 7].map(|_| key());
        settled_since(&health, first, ago(Duration::from_secs(10))?, jitter(0));
        overdue_legs(
            &health,
            &[&[first, a1], &[first, a2], &[first, a3], &[first, a4]],
            1,
            healthy,
        );
        overdue_legs(&health, &[&[second, b1], &[second, b2], &[second, b3]], 10, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();

        assert_eq!(sorted(vec![first, second]), sorted(judged_dead(&health.refresh(4))));
        Ok(())
    }

    /// A relayer on a dead one's legs that has three overdue replies on legs of its own is judged on
    /// those: only the replies the dead one explains are set aside.
    #[test]
    fn a_relayer_on_a_dead_ones_legs_should_still_be_judged_on_its_own_overdue_replies() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [dead, also, healthy] = [(); 3].map(|_| key());
        let [v, w, x, y, z1, z2, z3] = [(); 7].map(|_| key());
        settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
        overdue_legs(
            &health,
            &[
                &[dead, also],
                &[dead, also],
                &[dead, v],
                &[dead, w],
                &[dead, x],
                &[dead, y],
                &[also, z1],
                &[also, z2],
                &[also, z3],
            ],
            1,
            healthy,
        );
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        health.record_reply();

        assert_eq!(sorted(vec![dead, also]), sorted(judged_dead(&health.refresh(4))));
        Ok(())
    }

    /// Two dead relayers, `first` and `second`, behind a live relayer, `shared`, on every leg of both,
    /// so that `shared` collects the overdue replies of both, more than either has: who is judged
    /// dead, with a reply home through `shared` after they fell due or without one, and the three.
    fn judged_behind_a_shared_relayer(
        reply_through_shared: bool,
    ) -> anyhow::Result<(Vec<OffchainPublicKey>, [OffchainPublicKey; 4], RelayerHealth)> {
        let [shared, first, second, healthy] = [(); 4].map(|_| key());
        let [a1, a2, a3, b1, b2, b3] = [(); 6].map(|_| key());
        let legs: [&[OffchainPublicKey]; 6] = [
            &[shared, first, a1],
            &[shared, first, a2],
            &[shared, first, a3],
            &[shared, second, b1],
            &[shared, second, b2],
            &[shared, second, b3],
        ];
        let health = RelayerHealth::default();
        settled_since(&health, first, ago(Duration::from_secs(10))?, jitter(0));
        overdue_legs(&health, &legs, 1, healthy);
        backdate_all_open(&health, ago(ROUND_TRIP * 2)?);
        if reply_through_shared {
            health.note_home(&leg(&[shared, healthy]), Instant::now());
        }
        health.record_reply();
        Ok((
            sorted(judged_dead(&health.refresh(4))),
            [shared, first, second, healthy],
            health,
        ))
    }

    /// A reply home through the shared relayer after the replies fell due answers its races, so it is
    /// no suspect, and both dead ones are judged.
    #[test]
    fn a_relayer_shared_by_two_dead_ones_should_be_cleared_by_a_reply_through_it() -> anyhow::Result<()> {
        let (judged, [_, first, second, _], _) = judged_behind_a_shared_relayer(true)?;
        assert_eq!(sorted(vec![first, second]), judged);
        Ok(())
    }

    /// A known limitation, which [`explain_away`] states: with nothing home through the shared
    /// relayer, one dead relayer explains the lateness as well as two, the fewest are taken, and the
    /// shared one is judged in their place. This pins the outcome as it is, not as it should be: an
    /// `explain_away` that tells the two dead ones apart here changes this test and regresses
    /// nothing.
    #[test]
    fn a_relayer_shared_by_two_dead_ones_is_judged_in_their_place_as_a_known_limitation() -> anyhow::Result<()> {
        let (judged, [shared, ..], _) = judged_behind_a_shared_relayer(false)?;
        assert_eq!(vec![shared], judged);
        Ok(())
    }

    /// What that limitation costs once the verdict on the live relayer is confirmed: a reply over one of its
    /// healthy legs on a SURB minted before the verdict no longer clears it, as it does inside
    /// `VERDICT_CONFIRMATION`; a reply on a SURB minted since does. Until one comes, it waits for its overdue races
    /// to expire like any relayer judged dead (see `RelayerHealth::is_fresh_for`).
    #[rstest::rstest]
    #[case::before_confirmation(false)]
    #[case::once_confirmed(true)]
    fn a_relayer_judged_in_place_of_dead_ones_should_be_cleared_by_replies_as_its_verdict_allows(
        #[case] confirmed: bool,
    ) -> anyhow::Result<()> {
        let (judged, [shared, _, _, healthy], health) = judged_behind_a_shared_relayer(false)?;
        assert_eq!(vec![shared], judged);
        if confirmed {
            confirm_verdicts(&health);
        }
        let older = ago(Duration::from_secs(1))?;
        health.note_home(&leg(&[shared, healthy]), older);
        health.revive_by_reply(&leg(&[shared, healthy]), older);
        assert_eq!(
            !confirmed,
            !health.is_known_dead(&shared),
            "a reply on a SURB older than the verdict clears it only before the verdict is confirmed"
        );
        health.revive_by_reply(&leg(&[shared, healthy]), Instant::now());
        assert!(
            !health.is_known_dead(&shared),
            "a reply on a SURB minted since clears it"
        );
        Ok(())
    }

    /// A relayer that is always somewhat late has races open for that long as a matter of course;
    /// only replies out longer than it usually takes count against it.
    #[test]
    fn replies_out_no_longer_than_usual_should_not_make_a_black_hole() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let slow = key();
        settled_since(&health, slow, ago(Duration::from_secs(5))?, Duration::from_millis(500));
        let just_now = Instant::now()
            .checked_sub(Duration::from_millis(200))
            .context("monotonic clock younger than 200 ms")?;
        open_since(&health, slow, MIN_RACES as u8, just_now);
        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "out for less than its usual 500 ms"
        );

        let overdue = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .context("monotonic clock younger than two seconds")?;
        open_since(&health, slow, MIN_RACES as u8, overdue);
        // Other relayers' replies are coming home meanwhile.
        health.record_reply();
        assert_eq!(vec![slow], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// Expiry alone proves nothing: replies that never came home count as races lost by the whole
    /// time a SURB is remembered, so the relayer comes back at a sliver of health, not in full.
    #[test]
    fn a_dead_relayer_should_not_be_revived_to_full_health_by_expiry() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [black_hole, healthy] = [(); 2].map(|_| key());
        let expired = Instant::now()
            .checked_sub(PENDING_SURB_TTL + Duration::from_secs(1))
            .context("monotonic clock younger than a SURB's lifetime")?;
        settled_since(&health, healthy, Instant::now(), jitter(0));
        settled_since(&health, black_hole, expired - Duration::from_secs(1), jitter(0));
        open_since(&health, black_hole, 2 * MIN_RACES as u8, expired);

        let [revived, _] = health_after_flush(&health, &[black_hole, healthy])[..] else {
            anyhow::bail!("two relayers asked for");
        };
        assert!(!health.is_dead(&black_hole), "no reply is out any more");
        assert!(revived < 0.01, "revived to a sliver only, got {revived}");
        Ok(())
    }

    /// A relayer judged dead whose verdict then lapsed: the verdict is made, the flush after it finds it
    /// standing, and after that no overdue reply through it is out any more.
    fn put_on_probation(health: &RelayerHealth, relayer: OffchainPublicKey) -> anyhow::Result<()> {
        settled_since(health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        open_since(health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();
        health.refresh(4);
        anyhow::ensure!(health.is_dead(&relayer), "a black hole is judged dead");
        confirm_verdicts(health);
        backdate_open(health, relayer, ago(PENDING_SURB_TTL + Duration::from_secs(1))?);
        health.refresh(4);
        anyhow::ensure!(
            health.is_on_probation(&relayer) && !health.is_dead(&relayer),
            "the lapsed verdict leaves the relayer on probation"
        );
        Ok(())
    }

    fn published_health(health: &RelayerHealth, relayer: &OffchainPublicKey) -> f64 {
        health.published.get(relayer).map_or(1.0, |health| *health)
    }

    /// Probation lasts until a probe is out: the SURB minted through the relayer is that probe, and the next
    /// flush puts the relayer back to dead for its wait, with nothing new written off or advanced.
    #[test]
    fn a_probe_out_through_a_relayer_on_probation_should_send_it_back_to_dead() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        put_on_probation(&health, relayer)?;

        health.note_minted(&leg(&[relayer]));
        assert!(health.is_on_probation(&relayer), "on probation until the next flush");

        health.refresh(4);
        assert!(health.is_dead(&relayer));
        assert!(!health.is_on_probation(&relayer));
        assert_eq!(0.0, published_health(&health, &relayer));
        assert!(health.is_known_dead(&relayer));
        assert!(health.is_confirmed_dead(&relayer));
        Ok(())
    }

    /// No probe, no end to the probation: nothing but a SURB through the relayer itself counts as one.
    #[test]
    fn a_relayer_on_probation_should_stay_there_until_a_probe_is_out() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let (relayer, other) = (key(), key());
        put_on_probation(&health, relayer)?;

        for _ in 0..3 {
            health.refresh(4);
        }
        assert!(health.is_on_probation(&relayer));
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));

        health.note_minted(&leg(&[other]));
        health.refresh(4);
        assert!(
            health.is_on_probation(&relayer),
            "a SURB through another relayer is no probe"
        );
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));
        Ok(())
    }

    /// Dead again after its probe, the relayer waits, then goes on probation again; the second wait is as long
    /// as the first.
    #[test]
    fn a_relayer_dead_again_after_its_probe_should_lapse_when_its_wait_is_over() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        put_on_probation(&health, relayer)?;
        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));

        for _ in 0..3 {
            health.refresh(4);
        }
        assert!(health.is_dead(&relayer), "dead for as long as its wait lasts");
        assert_eq!(0.0, published_health(&health, &relayer));

        if let Some(mut until) = health.probe_wait.get_mut(&relayer) {
            *until = ago(Duration::from_secs(1))?;
        }
        health.refresh(4);
        assert!(health.is_on_probation(&relayer) && !health.is_dead(&relayer));
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));

        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        let until = *health
            .probe_wait
            .get(&relayer)
            .context("the second probe leaves a wait")?;
        let remaining = until.saturating_duration_since(Instant::now());
        assert!(
            remaining > Duration::from_secs(50) && remaining <= PENDING_SURB_TTL,
            "as long as the first wait: {remaining:?}"
        );
        Ok(())
    }

    /// A probe is written off before it comes home, and its reply still revives a relayer that is dead again,
    /// which forgets its waits with its death.
    #[test]
    fn a_probe_reply_should_revive_a_relayer_that_is_dead_again_and_forget_its_waits() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let health = recorder.registry.relayer_health();
        let relayer = key();
        put_on_probation(&health, relayer)?;
        recorder.registry.bumped.insert((*SESSION, relayer), Instant::now());
        recorder
            .registry
            .pending
            .insert(surb_id(7), pending_to(&[relayer], None, 0));
        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        assert!(health.probe_wait.contains_key(&relayer));

        recorder.registry.write_off_dead();
        recorder.on_replied(&surb_id(7));
        assert!(!health.is_known_dead(&relayer), "alive again");
        assert!(!health.probe_wait.contains_key(&relayer));
        assert!(!health.probed.contains_key(&relayer));
        Ok(())
    }

    /// A verdict about the hop from the counterparty is not probed by a SURB that reaches the relayer over the
    /// other hop.
    #[test]
    fn a_probe_over_the_hop_that_delivers_should_not_end_a_probation_about_the_other_hop() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let (relayer, other) = (key(), key());
        put_on_probation(&health, relayer)?;
        health.dead_over.insert(relayer, Hop::at(0));

        health.note_minted(&leg(&[other, relayer]));
        health.refresh(4);
        assert!(health.is_on_probation(&relayer), "the second position is the other hop");

        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        Ok(())
    }

    /// A relayer dead again with its probe out, after its probe is wiped: the next flush puts it on probation, and
    /// the next probe's wait is a minute.
    #[test]
    fn a_relayer_whose_probe_is_wiped_should_be_probed_again() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        put_on_probation(&health, relayer)?;
        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));

        health.probes_wiped();
        health.refresh(4);
        assert!(health.is_on_probation(&relayer) && !health.is_dead(&relayer));
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));

        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        let until = *health.probe_wait.get(&relayer).context("the new probe leaves a wait")?;
        let remaining = until.saturating_duration_since(Instant::now());
        assert!(
            remaining > Duration::from_secs(50) && remaining <= PENDING_SURB_TTL,
            "about a minute: {remaining:?}"
        );
        Ok(())
    }

    /// A probe counted but not yet acted on by a flush is forgotten: the relayer stays on probation until the next
    /// SURB minted through it.
    #[test]
    fn a_probe_counted_before_a_wipe_should_not_end_the_probation() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        put_on_probation(&health, relayer)?;
        health.note_minted(&leg(&[relayer]));

        health.probes_wiped();
        health.refresh(4);
        assert!(health.is_on_probation(&relayer), "the probe that was wiped is no probe");
        assert!(!health.is_dead(&relayer));

        health.note_minted(&leg(&[relayer]));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        assert!(!health.is_on_probation(&relayer));
        Ok(())
    }

    /// A dead verdict reaching a session advances its generation, which takes the probe of a relayer that is
    /// waiting on one: its wait ends, and the next flush puts it on probation.
    #[test]
    fn a_dead_verdict_reaching_a_session_should_end_the_wait_of_a_relayer_whose_probe_is_out() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = &registry.relayer_health;
        let [waiting, culprit] = [(); 2].map(|_| key());
        put_on_probation(health, waiting)?;
        health.note_minted(&leg(&[waiting]));
        health.refresh(4);
        assert!(health.is_dead(&waiting));
        assert!(
            health
                .probe_wait
                .get(&waiting)
                .is_some_and(|until| *until > Instant::now())
        );

        registry.pending.insert(surb_id(1), pending_to(&[culprit], None, 0));
        judge_dead(health, culprit);
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the verdict reaches the session"
        );

        assert!(
            !health.probe_wait.contains_key(&waiting),
            "its probe went with the stock"
        );
        health.refresh(4);
        assert!(health.is_on_probation(&waiting) && !health.is_dead(&waiting));
        Ok(())
    }

    /// A repeated StartSession advances the generation through `write_off_pending`, which takes the probe of a
    /// relayer waiting on one too.
    #[test]
    fn a_new_generation_for_a_session_should_end_the_wait_of_a_relayer_whose_probe_is_out() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = &registry.relayer_health;
        let waiting = key();
        put_on_probation(health, waiting)?;
        health.note_minted(&leg(&[waiting]));
        health.refresh(4);
        assert!(
            health
                .probe_wait
                .get(&waiting)
                .is_some_and(|until| *until > Instant::now())
        );

        registry.write_off_pending(&SESSION, Instant::now());

        assert!(
            !health.probe_wait.contains_key(&waiting),
            "its probe went with the stock"
        );
        health.refresh(4);
        assert!(health.is_on_probation(&waiting) && !health.is_dead(&waiting));
        Ok(())
    }

    /// Every key has a chain address and every pair of addresses an open channel.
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

    /// The probe is whatever SURB the codec mints over a return path through the relayer on probation; a SURB
    /// minted over another return path is none.
    #[tokio::test]
    async fn a_surb_minted_through_a_relayer_on_probation_should_be_its_probe() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(2);
        let (destination, relayer) = (peers[0], peers[1]);
        let recorder = recorder(graph);
        let health = recorder.registry.relayer_health();
        put_on_probation(&health, relayer)?;

        let routing = |return_path| ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: ValidatedPath::direct(destination, address()),
            return_paths: vec![return_path],
        };

        recorder.on_minted(&routing(ValidatedPath::direct(me, address())), &[surb_id(1)]);
        health.refresh(4);
        assert!(
            health.is_on_probation(&relayer),
            "a direct return path does not pass the relayer"
        );

        let resolver = OpenChannels(
            [me, destination, relayer]
                .into_iter()
                .map(|key| (key, address()))
                .collect(),
        );
        let through_relayer = ValidatedPath::new(
            destination,
            TransportPath::new([relayer, me]).context("a return path of two hops")?,
            &resolver,
        )
        .await
        .context("a return path through the relayer")?;

        recorder.on_minted(&routing(through_relayer), &[surb_id(2)]);
        assert!(
            health.is_on_probation(&relayer),
            "the probe is only noted until the flush"
        );
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        assert!(!health.is_on_probation(&relayer));
        assert_eq!(0.0, published_health(&health, &relayer));
        Ok(())
    }

    /// Time alone does not lift a verdict: the condition lapses once nothing is out through the
    /// relayer, and the relayer stays dead for all that matters (its health a sliver, its SURBs written
    /// off) however many flushes pass, until a reply comes home through it. A reply through anybody else
    /// is not that.
    #[test]
    fn a_dead_relayer_should_stay_dead_until_a_reply_comes_home_through_it() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let health = recorder.registry.relayer_health();
        let [black_hole, healthy] = [(); 2].map(|_| key());
        put_on_probation(&health, black_hole)?;

        for _ in 0..5 {
            health.refresh(4);
            assert!(health.is_known_dead(&black_hole));
            assert_eq!(PROBATION_HEALTH, published_health(&health, &black_hole));
        }

        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_to(&[healthy], None, 0));
        recorder.on_replied(&surb_id(1));
        health.refresh(4);
        assert!(
            health.is_known_dead(&black_hole),
            "a reply through another relayer proves nothing"
        );

        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_to(&[healthy, black_hole], None, 0));
        recorder.on_replied(&surb_id(2));
        assert!(
            !health.is_known_dead(&black_hole),
            "a reply home through it ends the verdict, whatever else is on the leg"
        );
        Ok(())
    }

    /// The lapse is a step down from dead, not a way back up: the relayer is published at exactly
    /// the probation health rather than at what its races would give it, and stays there.
    #[test]
    fn a_lapsed_verdict_should_put_the_relayer_on_probation_not_restore_its_health() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();
        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        assert_eq!(0.0, published_health(&health, &relayer));
        confirm_verdicts(&health);

        backdate_open(&health, relayer, ago(PENDING_SURB_TTL + Duration::from_secs(1))?);
        let changes = health.refresh(4);
        assert_eq!(
            vec![(relayer, 0.0, PROBATION_HEALTH)],
            changes,
            "from dead to probation, in one step and by that much"
        );
        assert!(!health.is_dead(&relayer));
        assert!(health.is_on_probation(&relayer));
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));

        assert!(health.refresh(4).is_empty(), "nothing moves it from there");
        assert_eq!(PROBATION_HEALTH, published_health(&health, &relayer));
        Ok(())
    }

    /// A probe is a SURB the counterparty spends over a relayer on probation, which the registry has
    /// already written off by the time it does; its reply still ends the probation, to the health the
    /// relayer's races give it, and that is a sliver while they hold the lost ones.
    #[rstest::rstest]
    #[case::probe_written_off_already(true)]
    #[case::probe_still_pending(false)]
    fn a_probe_reply_should_revive_a_relayer(#[case] written_off_first: bool) -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let health = recorder.registry.relayer_health();
        let relayer = key();
        put_on_probation(&health, relayer)?;
        // What a relayer that died has left once its settled races are forgotten: the replies it lost.
        if let Some(mut history) = health.relayers.get_mut(&relayer) {
            history.races.retain(Race::lost);
        }

        // The verdict that put it on probation advanced the session; a probe is no first verdict.
        recorder.registry.bumped.insert((*SESSION, relayer), Instant::now());
        recorder
            .registry
            .pending
            .insert(surb_id(7), pending_to(&[relayer], None, 0));
        if written_off_first {
            recorder.registry.write_off_dead();
            assert!(
                recorder.registry.pending.get(&surb_id(7)).is_none(),
                "the probe is written off, and out of the pending map"
            );
            assert_eq!(HashMap::from([(*SESSION, (1, 1.0))]), recorder.registry.invalid());
        }

        recorder.on_replied(&surb_id(7));
        assert!(!health.is_known_dead(&relayer), "alive again");

        let changes = health.refresh(4);
        let [(revived, previous, current)] = changes[..] else {
            anyhow::bail!("one relayer's health moves, got {changes:?}");
        };
        assert_eq!((relayer, PROBATION_HEALTH), (revived, previous));
        assert!(
            current > PROBATION_HEALTH && current < 0.01,
            "its lost races still hold it down: {current}"
        );
        recorder.registry.write_off_dead();
        assert!(recorder.registry.invalid().is_empty(), "its SURBs work again");
        Ok(())
    }

    /// A pair that was advanced stays so while the relayer is known dead, which is what holds a second
    /// bump back, not the cooldown: with the cooldown out of the way, a relayer that is a black hole
    /// again on probation still costs its sessions nothing.
    #[test]
    fn a_relayer_dying_again_on_probation_should_not_bump_the_session_again() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [relayer, measured] = [(); 2].map(|_| key());
        // A relayer with a history of its own: once the races of the one on probation have expired it
        // is the bar that one is overdue by.
        settled_since(&health, measured, ago(Duration::from_secs(10))?, jitter(0));
        settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();
        registry.pending.insert(surb_id(1), pending_to(&[relayer], None, 0));
        health.refresh(4);
        assert!(health.is_dead(&relayer));
        confirm_verdicts(&health);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the first verdict bumps");

        backdate_open(&health, relayer, ago(PENDING_SURB_TTL + Duration::from_secs(1))?);
        health.refresh(4);
        assert!(health.is_on_probation(&relayer));

        registry.pending.insert(surb_id(2), pending_to(&[relayer], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "a probe on probation bumps nothing"
        );
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "the first verdict's count went with the wipe, only the probe is counted"
        );

        for mut entry in registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(1))?);
        health.record_reply();
        health.refresh(4);
        assert!(health.is_dead(&relayer), "a black hole again, and so dead again");
        assert!(!health.is_on_probation(&relayer));

        registry.pending.insert(surb_id(3), pending_to(&[relayer], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "the pair stayed bumped through the lapse, so this is no first verdict, cooldown or not"
        );
        assert_eq!(HashMap::from([(*SESSION, (2, 1.0))]), registry.invalid());
        Ok(())
    }

    /// The wipe takes the SURBs the count stood for, so the count goes with it. Keeping it would make the
    /// balancer hold the counterparty that many SURBs above its target for as long as the relayer stays
    /// known dead, which can be for good. What is written off after the bump is the probes minted since.
    #[test]
    fn a_bumped_session_should_drop_the_written_off_count_of_the_wiped_stock() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        for seed in 1..=3 {
            registry.pending.insert(surb_id(seed), pending_to(&[dead], None, 0));
        }
        judge_dead(&registry.relayer_health, dead);

        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the verdict bumps the session"
        );
        assert!(
            registry.invalid().is_empty(),
            "the three SURBs counted are gone with the stock they were in"
        );

        registry.pending.insert(surb_id(4), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "the relayer is still dead, nothing more is bumped"
        );
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "only the SURB minted through it since is written off"
        );
    }

    /// Dead, then on probation for longer than the cooldown: a pair advanced in this death is not advanced
    /// again however long that takes, so the cooldown guards only what follows a revival.
    #[test]
    fn a_pair_bumped_once_stays_bumped_while_the_relayer_is_known_dead() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        judge_dead(&health, dead);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the verdict bumps");

        health.dead.remove(&dead);
        health.probation.insert(dead);
        for mut entry in registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        registry.pending.insert(surb_id(2), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "on probation past the cooldown, the pair is still bumped"
        );
        assert_eq!(
            1,
            registry.bumped.len(),
            "the mark outlives the cooldown while the relayer is known dead"
        );

        health.probation.remove(&dead);
        judge_dead(&health, dead);
        registry.pending.insert(surb_id(3), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "and so it is when it dies again there"
        );
        Ok(())
    }

    /// Writing off one pseudonym's pending SURBs leaves the others', and keeps the legs of what it takes.
    #[test]
    fn writing_off_pending_surbs_takes_only_that_pseudonyms_and_keeps_their_legs() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let relayer = key();
        let other = HoprPseudonym::random();
        registry.pending.insert(surb_id(1), pending_to(&[relayer], None, 0));
        let mut elsewhere = pending_to(&[relayer], None, 0);
        elsewhere.pseudonym = other;
        registry.pending.insert(surb_id(2), elsewhere);

        registry.write_off_pending(&SESSION, Instant::now() + Duration::from_secs(1));

        assert!(
            !registry.pending.contains_key(&surb_id(1)),
            "the pseudonym's SURB is taken"
        );
        assert!(
            registry.written_off_legs.contains_key(&surb_id(1)),
            "its leg is kept, so a reply on it still proves the relayers alive"
        );
        assert!(
            registry.pending.contains_key(&surb_id(2)),
            "another pseudonym's SURB is left"
        );
        assert!(!registry.written_off_legs.contains_key(&surb_id(2)));
        Ok(())
    }

    /// A pending write-off waits for a walk already running, so two walks cannot both settle one SURB.
    #[test]
    fn writing_off_pending_surbs_waits_for_a_running_walk() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_to(&[key()], None, 0));

        let walk = registry.write_off_walk.lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker = {
            let registry = registry.clone();
            std::thread::spawn(move || {
                let _ = started_tx.send(());
                registry.write_off_pending(&SESSION, Instant::now() + Duration::from_secs(1));
            })
        };
        started_rx.recv().context("the write-off thread never started")?;
        // The thread is blocked on the lock, or about to be: either way it cannot have walked yet.
        assert!(
            registry.pending.contains_key(&surb_id(1)),
            "nothing is written off while the walk runs"
        );

        drop(walk);
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("the write-off thread panicked"))?;
        assert!(
            !registry.pending.contains_key(&surb_id(1)),
            "written off once the walk is done"
        );
        assert!(
            registry.written_off_legs.contains_key(&surb_id(1)),
            "and its leg is kept"
        );
        Ok(())
    }

    /// SURBs minted at or after the cutoff, the new generation's own, stay pending.
    #[test]
    fn writing_off_pending_surbs_leaves_those_minted_after_the_cutoff() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let relayer = key();
        let cutoff = Instant::now();
        let mut stale = pending_to(&[relayer], None, 0);
        stale.minted_at = ago(Duration::from_secs(1))?;
        registry.pending.insert(surb_id(1), stale);
        let mut fresh = pending_to(&[relayer], None, 0);
        fresh.minted_at = cutoff;
        registry.pending.insert(surb_id(2), fresh);

        registry.write_off_pending(&SESSION, cutoff);

        assert!(
            !registry.pending.contains_key(&surb_id(1)),
            "the older SURB is written off"
        );
        assert!(
            registry.pending.contains_key(&surb_id(2)),
            "one minted at the cutoff stays"
        );
        Ok(())
    }

    /// A new SURB generation takes the session's older SURBs out of the invalid stock, judged by when they were
    /// minted: one a racing walk wrote off only after the cutoff goes too, while a SURB of the new generation counts.
    #[test]
    fn writing_off_pending_surbs_drops_the_older_generation_from_the_invalid_stock() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let (early, raced, fresh) = (key(), key(), key());
        let minted_old = ago(Duration::from_secs(2))?;
        let written_early = ago(Duration::from_secs(1))?;
        let cutoff = Instant::now();
        let after = cutoff + Duration::from_millis(1);
        {
            let mut session = registry.written_off.entry(*SESSION).or_default();
            for (relayer, at, minted_at) in [
                (early, written_early, minted_old),
                // Written off after the cutoff, but minted before it: gone with the old generation.
                (raced, after, minted_old),
                (fresh, after, cutoff),
            ] {
                session
                    .entry(relayer)
                    .or_default()
                    .push_back(WriteOff { at, minted_at });
            }
        }
        let count = |registry: &SurbRoundTripRegistry| registry.invalid().get(&*SESSION).map(|(count, _)| *count);
        assert_eq!(Some(3), count(&registry));

        registry.write_off_pending(&SESSION, cutoff);
        assert_eq!(Some(1), count(&registry), "only the new generation's write-off counts");
        Ok(())
    }

    /// A reply home through the relayer revives it, and from then on the cooldown guards a quick
    /// re-death. Once it has run out, a relayer that dies again is a new verdict and bumps.
    #[test]
    fn a_revived_relayer_that_dies_again_after_the_cooldown_is_bumped_again() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        judge_dead(&health, dead);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the verdict bumps");

        registry.pending.insert(surb_id(2), pending_to(&[dead], None, 0));
        recorder.on_replied(&surb_id(2));
        assert!(!health.is_known_dead(&dead), "revived by a reply");
        registry.write_off_dead();
        assert_eq!(
            1,
            registry.bumped.len(),
            "the mark is kept for the cooldown after the revival"
        );

        judge_dead(&health, dead);
        registry.pending.insert(surb_id(3), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "a quick re-death is inside the cooldown"
        );

        health.dead.remove(&dead);
        for mut entry in registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        registry.write_off_dead();
        assert!(
            registry.bumped.is_empty(),
            "revived and past the cooldown, the mark is dropped"
        );

        // Stock minted before the verdict, as a bump needs.
        registry.pending.insert(surb_id(4), pending_to(&[dead], None, 0));
        judge_dead(&health, dead);
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "a death after the cooldown is a new verdict"
        );
        Ok(())
    }

    /// Dead for longer than the cooldown, then revived: the cooldown runs from the revival and not from
    /// the advance, so a quick re-death right after a long death costs the session nothing more.
    #[test]
    fn a_relayer_revived_after_a_long_death_should_be_guarded_from_its_revival() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        judge_dead(&health, dead);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the verdict bumps");

        // Dead for longer than the cooldown, with the flushes going on all along.
        for mut entry in registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        assert!(
            registry.write_off_dead().is_empty(),
            "still dead, nothing more is bumped"
        );

        registry.pending.insert(surb_id(2), pending_to(&[dead], None, 0));
        recorder.on_replied(&surb_id(2));
        assert!(!health.is_known_dead(&dead), "revived by a reply");
        registry.write_off_dead();
        assert_eq!(
            1,
            registry.bumped.len(),
            "the mark is kept for the cooldown after the revival, however long the death before it"
        );

        judge_dead(&health, dead);
        registry.pending.insert(surb_id(3), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "a quick re-death after a long death is inside the cooldown"
        );
        Ok(())
    }

    /// Only stock advances a generation. A session the wipe never reached has no mark for the dead
    /// relayer, one opened since or one with nothing through it at the time, and its probes through the
    /// relayer, while it is dead, on probation or dead again, are written off without costing it its
    /// stock. Stock minted before the death still reports its session in the same pass as a probe.
    #[test]
    fn a_probe_should_not_bump_a_session_the_wipe_never_reached() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        let unreached = HoprPseudonym::random();
        let probe_for = |pseudonym| PendingSurb {
            exit_tag: 0,
            pseudonym,
            ..pending_to(&[dead], None, 0)
        };

        judge_dead(&health, dead);
        health.known_dead_since.insert(dead, ago(Duration::from_secs(2))?);
        registry.pending.insert(
            surb_id(1),
            PendingSurb {
                exit_tag: 0,
                minted_at: ago(Duration::from_secs(5))?,
                ..pending_to(&[dead], None, 0)
            },
        );
        registry.pending.insert(surb_id(2), probe_for(*SESSION));
        registry.pending.insert(surb_id(3), probe_for(unreached));
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the stock minted before the death bumps its session; the probes bump nothing"
        );
        assert!(
            registry.invalid().contains_key(&unreached),
            "the probe is written off all the same"
        );

        health.dead.remove(&dead);
        health.confirmed.remove(&dead);
        health.probation.insert(dead);
        registry.pending.insert(surb_id(4), probe_for(unreached));
        assert!(
            registry.write_off_dead().is_empty(),
            "a probe through a relayer on probation"
        );

        health.probation.remove(&dead);
        judge_dead(&health, dead);
        registry.pending.insert(surb_id(5), probe_for(unreached));
        assert!(
            registry.write_off_dead().is_empty(),
            "nor once the relayer is dead again: the death began before the probe"
        );
        Ok(())
    }

    /// A lost neighbour only re-plans the paths; its SURBs are not written off, as they work again
    /// once it is back, and during an outage of every path no replacement could arrive anyway.
    #[test]
    fn a_lost_neighbour_should_not_write_off_its_surbs() {
        let registry = SurbRoundTripRegistry::default();
        let [neighbour, middle] = [(); 2].map(|_| key());
        registry
            .pending
            .insert(surb_id(1), pending_to(&[middle, neighbour], None, 0));
        registry
            .pending
            .insert(surb_id(2), pending_to(&[neighbour, middle], None, 0));
        let health = &registry.relayer_health;

        health.set_neighbour_connected(neighbour, false);
        assert!(registry.invalid().is_empty());
        assert!(!health.is_dead(&neighbour), "no verdict on the relayer itself");
        assert!(health.take_neighbour_change());
        assert!(!health.take_neighbour_change(), "a change is reported once");

        health.set_neighbour_connected(neighbour, true);
        assert!(registry.invalid().is_empty());
        assert!(health.take_neighbour_change());
    }

    #[test]
    fn settling_a_race_should_close_it() {
        let health = RelayerHealth::default();
        let [early, late] = [(); 2].map(|_| key());
        health.open_race(&leg(&[late]), surb_id(1), &leg(&[early]), ROUND_TRIP);
        health.record_race(&leg(&[late]), surb_id(1), &leg(&[early]), ROUND_TRIP, jitter(0));

        assert_eq!(0, open_races_of(&health, &late));
        assert_eq!(1, margins_of(&health, &late).len());
    }

    /// Health is measured against the fastest round-trip any relayer made, so relayers late
    /// against a third keep their order.
    #[test]
    fn relayers_finishing_late_should_be_ordered_by_how_late() {
        let health = RelayerHealth::default();
        let [outsider, late, later] = [(); 3].map(|_| key());
        for i in 0..20 {
            health.record_race(
                &leg(&[late]),
                surb_id(0),
                &leg(&[outsider]),
                ROUND_TRIP,
                Duration::from_secs(1) + jitter(i),
            );
            health.record_race(
                &leg(&[later]),
                surb_id(0),
                &leg(&[outsider]),
                ROUND_TRIP,
                Duration::from_secs(3) + jitter(i),
            );
        }

        let factors = health_after_flush(&health, &[late, later]);
        assert!(1.0 > factors[0] && factors[0] > factors[1], "{factors:?}");
    }

    /// A health that moved within the uncertainty of the relayer's own races is noise; reporting it
    /// would re-plan every path on every flush.
    #[test]
    fn a_health_within_its_own_uncertainty_should_not_be_reported_again() {
        let health = RelayerHealth::default();
        let [fast, stalled] = [(); 2].map(|_| key());
        let mut race = |i| {
            health.record_race(
                &leg(&[stalled]),
                surb_id(0),
                &leg(&[fast]),
                ROUND_TRIP,
                Duration::from_secs(3) + jitter(i),
            )
        };
        (0..20).for_each(&mut race);
        assert_eq!(1, health.refresh(4).len(), "precondition: reported once stalled");

        (20..24).for_each(&mut race);
        assert!(health.refresh(4).is_empty());
    }

    /// Whatever two SURBs of one packet spent in the replier's store, they spent together, so only
    /// the gap between their replies counts against the later one. The SURB that loses is the one the
    /// replier spent first: it is home second, which is the abnormal order a race opens in.
    #[test]
    fn a_race_should_be_settled_by_the_gap_between_the_two_replies() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let [early, late] = [(); 2].map(|_| key());
        let minted_at = Instant::now();
        let first_spent = FIRST_SPENT_INDEX;
        let pending_via = |relayer, partner| PendingSurb {
            exit_tag: 0,
            minted_at,
            ..pending_to(
                &[relayer],
                Some(partner),
                if relayer == late { first_spent } else { 1 - first_spent },
            )
        };
        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_via(early, surb_id(2)));
        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_via(late, surb_id(1)));
        let health = &recorder.registry.relayer_health;

        recorder.on_replied(&surb_id(1));
        assert!(
            margins_of(health, &early).is_empty(),
            "no race settled until both are home"
        );
        assert_eq!(
            1,
            open_races_of(health, &late),
            "the reply still out is a race already being lost"
        );
        let mut waiting = recorder
            .registry
            .pending
            .get(&surb_id(2))
            .context("the late SURB is out")?;
        let (relayers, home) = waiting.partner_replied.context("its partner is home")?;
        waiting.partner_replied = Some((relayers, home.checked_sub(Duration::from_millis(20)).context("clock")?));
        recorder.registry.pending.insert(surb_id(2), waiting);
        recorder.on_replied(&surb_id(2));
        assert_eq!(0, open_races_of(health, &late));

        let lost_by = margins_of(health, &late);
        assert_eq!(1, lost_by.len());
        assert!(
            lost_by[0] >= 0.02,
            "the later reply loses by the gap, got {}",
            lost_by[0]
        );
        assert_eq!(vec![-lost_by[0]], margins_of(health, &early));
        Ok(())
    }

    #[test]
    fn invalid_surbs_should_be_counted_per_session_and_relative_to_what_is_outstanding() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, alive] = [(); 2].map(|_| key());
        let other = HoprPseudonym::random();
        for (seed, relayer) in [(1, dead), (2, alive), (3, alive), (4, alive)] {
            registry.pending.insert(surb_id(seed), pending_to(&[relayer], None, 0));
        }
        registry.pending.insert(
            surb_id(5),
            PendingSurb {
                exit_tag: 0,
                pseudonym: other,
                ..pending_to(&[dead], None, 0)
            },
        );
        registry.write_off_dead();
        assert!(registry.invalid().is_empty(), "nothing is dead yet");

        // Both sessions were advanced for this relayer already, so what is counted is not wiped with them.
        registry.bumped.insert((*SESSION, dead), Instant::now());
        registry.bumped.insert((other, dead), Instant::now());
        judge_dead(&registry.relayer_health, dead);
        registry.write_off_dead();
        assert_eq!(
            HashMap::from([(*SESSION, (1, 0.25)), (other, (1, 1.0))]),
            registry.invalid()
        );
    }

    /// The counterparty holds dead SURBs long after we stop remembering them as pending, and a lapsed
    /// verdict is only a timeout: the write-off ends when a reply through the relayer comes home.
    #[test]
    fn written_off_surbs_should_stay_invalid_until_a_reply_proves_their_relayer() {
        let (graph, ..) = graph_with(1);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let [dead, alive] = [(); 2].map(|_| key());
        for (seed, relayer) in [(1, dead), (2, alive)] {
            registry.pending.insert(surb_id(seed), pending_to(&[relayer], None, 0));
        }
        // The session was advanced for this relayer already, so what is counted is not wiped with it.
        registry.bumped.insert((*SESSION, dead), Instant::now());
        judge_dead(&registry.relayer_health, dead);
        registry.write_off_dead();

        for seed in [1, 2] {
            registry.pending.remove(&surb_id(seed));
        }
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "pending SURBs gone, the written-off one still counts"
        );

        // The verdict lapses: the relayer goes on probation, which is still known dead.
        registry.relayer_health.dead.remove(&dead);
        registry.relayer_health.probation.insert(dead);
        registry.write_off_dead();
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "a lapsed verdict is no evidence of recovery"
        );

        registry.pending.insert(surb_id(4), pending_to(&[alive], None, 0));
        recorder.on_replied(&surb_id(4));
        registry.write_off_dead();
        assert!(
            !registry.invalid().is_empty(),
            "a reply over another relayer proves nothing"
        );

        registry.pending.insert(surb_id(5), pending_to(&[dead], None, 0));
        recorder.on_replied(&surb_id(5));
        assert!(
            !registry.relayer_health.is_known_dead(&dead),
            "a reply through it ends the probation"
        );
        registry.write_off_dead();
        assert!(
            registry.invalid().is_empty(),
            "a reply through it proves the relayer works again, and the next flush drops the write-off"
        );

        judge_dead(&registry.relayer_health, dead);
        registry.pending.insert(surb_id(3), pending_to(&[dead], None, 0));
        registry.write_off_dead();
        registry.forget_session(&SESSION);
        assert!(registry.invalid().is_empty(), "a closed session is forgotten");
    }

    /// A verdict reaching a session is reported once, so that the caller advances its SURB generation
    /// once. Only the SURBs through the dead relayer are written off: the generation advance takes the
    /// counterparty's healthy ones along, but that is the counterparty's loss to report (and the
    /// balancer's to reset), not a verdict about those SURBs.
    #[test]
    fn a_dead_verdict_should_bump_a_session_once_and_write_off_only_its_surbs_through_the_relayer() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, alive] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        registry.pending.insert(surb_id(2), pending_to(&[alive], None, 0));
        registry.pending.insert(surb_id(3), pending_to(&[alive], None, 0));
        judge_dead(&registry.relayer_health, dead);

        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the verdict reaches the session once"
        );
        assert!(
            registry.pending.get(&surb_id(1)).is_none(),
            "the SURB through the dead relayer is written off"
        );
        assert!(
            registry.pending.get(&surb_id(2)).is_none() && registry.pending.get(&surb_id(3)).is_none(),
            "the healthy two are not written off, but the wipe takes them all the same: they will never be spent, so \
             they are no longer expected back"
        );
        assert!(
            registry.invalid().is_empty(),
            "the wipe takes the SURB that was counted, and the count goes with it"
        );

        registry.pending.insert(surb_id(4), pending_to(&[dead], None, 0));
        registry.pending.insert(surb_id(5), pending_to(&[alive], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "a standing verdict writes off what still routes through the relayer, but bumps nothing more"
        );
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0 / 2.0))]),
            registry.invalid(),
            "one SURB of the two minted since the wipe runs through the dead relayer"
        );

        registry.relayer_health.dead.remove(&dead);
        assert!(registry.write_off_dead().is_empty());
        assert!(registry.invalid().is_empty(), "the write-off lapses with the verdict");
    }

    /// Two relayers judged dead in the same flush make one bump for the session, not two.
    #[test]
    fn two_dead_relayers_reaching_a_session_together_should_bump_it_once() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, also_dead] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        registry.pending.insert(surb_id(2), pending_to(&[also_dead], None, 0));
        judge_dead(&registry.relayer_health, dead);
        judge_dead(&registry.relayer_health, also_dead);

        assert_eq!(vec![*SESSION], registry.write_off_dead());
        assert!(
            registry.invalid().is_empty(),
            "the bump took both counts with the stock"
        );
        assert_eq!(2, registry.bumped.len(), "both pairs are marked");
    }

    /// A relayer a reply came home through is alive again, and one that is still dead after all is judged
    /// dead anew. Each bump costs the counterparty its whole stock, so the second verdict is written off
    /// but not acted on within the cooldown. (Removing it from `dead` stands for the reply.) What follows
    /// the cooldown is `a_revived_relayer_that_dies_again_after_the_cooldown_is_bumped_again`.
    #[test]
    fn a_verdict_refiring_within_the_cooldown_should_write_off_but_not_bump() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        judge_dead(&registry.relayer_health, dead);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the first verdict bumps");

        registry.relayer_health.dead.remove(&dead);
        assert!(registry.write_off_dead().is_empty());
        assert!(
            registry.invalid().is_empty(),
            "nothing is written off for a relayer that recovered"
        );

        judge_dead(&registry.relayer_health, dead);
        registry.pending.insert(surb_id(2), pending_to(&[dead], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "the same pair, re-reached inside the cooldown, is not bumped again"
        );
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "but the SURB through the relayer is written off all the same"
        );
    }

    /// The cooldown is per pair: a second relayer judged dead for the same session is a new verdict.
    #[test]
    fn the_cooldown_should_hold_per_relayer() {
        let registry = SurbRoundTripRegistry::default();
        let [first, second] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[first], None, 0));
        judge_dead(&registry.relayer_health, first);
        assert_eq!(vec![*SESSION], registry.write_off_dead());

        registry.pending.insert(surb_id(2), pending_to(&[second], None, 0));
        judge_dead(&registry.relayer_health, second);
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "a different relayer is not covered by the first one's cooldown"
        );
    }

    #[test]
    fn forgetting_a_session_should_drop_its_cooldown() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        let other = HoprPseudonym::random();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        registry.pending.insert(
            surb_id(2),
            PendingSurb {
                exit_tag: 0,
                pseudonym: other,
                ..pending_to(&[dead], None, 0)
            },
        );
        judge_dead(&registry.relayer_health, dead);
        let reached = registry.write_off_dead();
        assert_eq!(2, reached.len());
        assert_eq!(2, registry.bumped.len());

        registry.forget_session(&SESSION);
        assert_eq!(
            vec![(other, dead)],
            registry.bumped.iter().map(|entry| *entry.key()).collect::<Vec<_>>(),
            "only the closed session's cooldown goes"
        );

        // A session of the same pseudonym that starts afresh is not held back by the old one's cooldown.
        registry.relayer_health.dead.remove(&dead);
        registry.write_off_dead();
        // Stock minted before the verdict, as a bump needs.
        registry.pending.insert(surb_id(3), pending_to(&[dead], None, 0));
        judge_dead(&registry.relayer_health, dead);
        assert_eq!(vec![*SESSION], registry.write_off_dead());
    }

    #[test]
    fn invalid_updates_should_reapply_every_mark_and_clear_the_vanished() {
        let [kept, gone, new] = [(); 3].map(|_| HoprPseudonym::random());
        let previous = HashMap::from([(kept, (5, 0.5)), (gone, (2, 0.1))]);
        let current = HashMap::from([(kept, (5, 0.5)), (new, (1, 1.0))]);

        let mut updates = invalid_updates(&previous, &current);
        updates.sort_by_key(|(session, _)| *session);
        let mut expected = vec![(kept, (5, 0.5)), (new, (1, 1.0)), (gone, (0, 0.0))];
        expected.sort_by_key(|(session, _)| *session);
        assert_eq!(expected, updates, "unchanged marks too, for sessions opened since");
    }

    /// The graph learns the verdict before the re-plan, so the re-plan avoids the relayer; the
    /// write-off comes after, so the refill it triggers goes over the new paths.
    #[tokio::test]
    async fn a_dead_verdict_should_reach_the_graph_before_the_replan_and_the_write_off_after() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let [dead] = peers[..] else {
            anyhow::bail!("one peer asked for");
        };
        graph.add_edge(&me, &dead)?;
        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        let health = registry.relayer_health();
        settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, dead, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();

        let seen_at_replan = std::cell::Cell::new(None);
        let first_flush = refresh_relayer_health(
            &registry,
            &graph,
            4,
            1.0,
            |_, _| Cover::Unknown,
            || async {
                let edge_health = graph.edge(&me, &dead).and_then(|edge| edge.health());
                seen_at_replan.set(Some((edge_health, registry.pending.get(&surb_id(1)).is_some())));
            },
        )
        .await;

        assert_eq!(
            Some((Some(0.0), true)),
            seen_at_replan.get(),
            "the graph has the verdict, and the SURB is not written off yet"
        );
        assert!(
            first_flush.is_empty() && registry.pending.get(&surb_id(1)).is_some(),
            "the verdict acts on the graph at once, but on the stock only once the next flush confirms it"
        );

        // The next flush, a second later, finds the relayer still dead.
        confirm_verdicts(&health);
        let bumped = refresh_relayer_health(&registry, &graph, 4, 1.0, |_, _| Cover::Unknown, || async {}).await;
        assert!(
            registry.pending.get(&surb_id(1)).is_none(),
            "written off once confirmed: out of the pending map"
        );
        assert!(
            registry.invalid().is_empty(),
            "and the bump it led to took the count with the stock"
        );
        assert_eq!(
            vec![*SESSION],
            bumped,
            "the session the verdict reached is handed back for its SURB generation to be advanced"
        );
        Ok(())
    }

    /// At weight `0` the verdict is not acted on at all: nothing is written off, no session is handed back.
    #[tokio::test]
    async fn a_confirmed_dead_verdict_should_write_off_nothing_at_weight_zero() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let [dead] = peers[..] else {
            anyhow::bail!("one peer asked for");
        };
        graph.add_edge(&me, &dead)?;
        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        let health = registry.relayer_health();
        settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, dead, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();

        refresh_relayer_health(&registry, &graph, 4, 0.0, |_, _| Cover::Unknown, || async {}).await;
        confirm_verdicts(&health);
        let bumped = refresh_relayer_health(&registry, &graph, 4, 0.0, |_, _| Cover::Unknown, || async {}).await;

        assert!(bumped.is_empty(), "no session is handed back for a generation advance");
        assert!(!registry.has_write_offs(), "nothing is written off");
        Ok(())
    }

    /// The graph keeps health on edges, so an edge added after a verdict gets it on the next flush.
    #[tokio::test]
    async fn an_edge_added_after_a_verdict_should_carry_it_from_the_next_flush() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let [dead] = peers[..] else {
            anyhow::bail!("one peer asked for");
        };
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        settled_since(&health, dead, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, dead, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();
        refresh_relayer_health(&registry, &graph, 4, 1.0, |_, _| Cover::Unknown, || async {}).await;

        graph.add_edge(&me, &dead)?;
        refresh_relayer_health(&registry, &graph, 4, 1.0, |_, _| Cover::Unknown, || async {}).await;
        assert_eq!(Some(0.0), graph.edge(&me, &dead).and_then(|edge| edge.health()));
        Ok(())
    }

    /// What the health weight is applied to.
    #[derive(Clone, Copy)]
    enum Standing {
        Judged,
        Dead,
        OnProbation,
    }

    /// Lagging two seconds behind 0.2 s round trips is judged health 0.1; dead is 0, probation a
    /// millionth. The weight is the exponent they are all raised to.
    #[rstest::rstest]
    #[case::as_judged(1.0, Standing::Judged, 0.1)]
    #[case::harsher(2.0, Standing::Judged, 0.01)]
    #[case::switched_off(0.0, Standing::Judged, 1.0)]
    #[case::dead(1.0, Standing::Dead, 0.0)]
    #[case::switched_off_for_the_dead(0.0, Standing::Dead, 1.0)]
    #[case::on_probation(1.0, Standing::OnProbation, PROBATION_HEALTH)]
    #[case::on_probation_tempered(0.5, Standing::OnProbation, 1e-3)]
    #[case::switched_off_for_probation(0.0, Standing::OnProbation, 1.0)]
    #[tokio::test]
    async fn the_health_weight_should_shape_what_the_graph_gets(
        #[case] weight: f64,
        #[case] standing: Standing,
        #[case] recorded: f64,
    ) -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let [relayer] = peers[..] else {
            anyhow::bail!("one peer asked for");
        };
        graph.add_edge(&me, &relayer)?;
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        match standing {
            Standing::Judged => settled_since(&health, relayer, ago(Duration::from_secs(1))?, Duration::from_secs(2)),
            Standing::Dead => {
                settled_since(&health, relayer, ago(Duration::from_secs(10))?, jitter(0));
                open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
                health.record_reply();
            }
            Standing::OnProbation => put_on_probation(&health, relayer)?,
        }
        refresh_relayer_health(&registry, &graph, 4, weight, |_, _| Cover::Unknown, || async {}).await;

        let on_edge = graph.edge(&me, &relayer).and_then(|edge| edge.health()).unwrap_or(1.0);
        assert!((on_edge - recorded).abs() < 1e-9, "got {on_edge}");
        Ok(())
    }

    /// The second SURB of a pair is home and the first is not. The replier spends the first first, so a
    /// first that is out while the second is home is a race its relayer is losing, and the late reply
    /// settles it against that relayer.
    #[test]
    fn a_first_surb_still_out_while_the_second_is_home_should_count_against_its_relayer() {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let [late, home] = [(); 2].map(|_| key());
        let pending_via = |relayer, partner, pair_index| pending_to(&[relayer], Some(partner), pair_index);
        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_via(late, surb_id(2), 0));
        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_via(home, surb_id(1), 1));

        recorder.on_replied(&surb_id(2));
        assert_eq!(1, open_races_of(&recorder.registry.relayer_health, &late));

        recorder.on_replied(&surb_id(1));
        assert!(
            recorder
                .registry
                .relayer_health
                .relayers
                .get(&late)
                .is_some_and(|history| !history.races.is_empty()),
            "a late reply settles a race against its relayer"
        );
    }

    /// Under FIFO the replier spends a pair's first SURB first. The first coming home and then the
    /// second is the normal order, and says nothing about either relayer: the second trails by the
    /// replier's pace. Only the second coming home while the first is still out is a race, and the
    /// first's relayer loses it by however much later it gets there.
    #[test]
    fn under_fifo_the_first_surb_home_opens_no_race_and_the_second_home_first_does() {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let health = &recorder.registry.relayer_health;
        let pending_via = |relayer, partner, pair_index| pending_to(&[relayer], Some(partner), pair_index);

        // The normal order: first home, then second.
        let [first, second] = [(); 2].map(|_| key());
        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_via(first, surb_id(2), 0));
        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_via(second, surb_id(1), 1));
        recorder.on_replied(&surb_id(1));
        assert_eq!(0, open_races_of(health, &first));
        assert_eq!(
            0,
            open_races_of(health, &second),
            "the first coming home first opens no race on the second"
        );
        recorder.on_replied(&surb_id(2));
        assert!(margins_of(health, &first).is_empty() && margins_of(health, &second).is_empty());

        // The abnormal order: second home while the first is still out.
        let [spent_first, spent_second] = [(); 2].map(|_| key());
        recorder
            .registry
            .pending
            .insert(surb_id(3), pending_via(spent_first, surb_id(4), 0));
        recorder
            .registry
            .pending
            .insert(surb_id(4), pending_via(spent_second, surb_id(3), 1));
        recorder.on_replied(&surb_id(4));
        assert_eq!(
            1,
            open_races_of(health, &spent_first),
            "the first is out while the second is home"
        );
        assert_eq!(0, open_races_of(health, &spent_second));
        recorder.on_replied(&surb_id(3));
        assert_eq!(
            0,
            open_races_of(health, &spent_first),
            "and settled once it is home too"
        );
        assert_eq!(1, margins_of(health, &spent_first).len());
        assert_eq!(1, margins_of(health, &spent_second).len());
    }

    /// A replier that pauses between the two replies of a pair (a settle, a phase change, idle) must not
    /// raise the bar a reply has to stay out longer than to count as overdue. Under FIFO the pause falls
    /// between the first-spent SURB and the second, the normal order, which settles no race; had it
    /// settled one, the pause would have become the relayer's largest margin, and a dead relayer would
    /// only read as overdue after that long.
    #[test]
    fn a_pause_in_the_repliers_stream_must_not_inflate_the_overdue_bar_under_fifo() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let health = &recorder.registry.relayer_health;
        let [slow, other] = [(); 2].map(|_| key());
        let pause = Duration::from_secs(10);

        // Pairs replied in the normal order with ten seconds between the replies.
        for pair in 0..MIN_RACES as u8 {
            let (first, second) = (surb_id(1 + 2 * pair), surb_id(2 + 2 * pair));
            recorder
                .registry
                .pending
                .insert(first, pending_to(&[slow], Some(second), 0));
            recorder
                .registry
                .pending
                .insert(second, pending_to(&[other], Some(first), 1));
            recorder.on_replied(&first);
            let mut waiting = recorder
                .registry
                .pending
                .get(&second)
                .context("the second SURB is out")?;
            let (relayers, home) = waiting.partner_replied.context("its partner is home")?;
            waiting.partner_replied = Some((relayers, home.checked_sub(pause).context("clock")?));
            recorder.registry.pending.insert(second, waiting);
            recorder.on_replied(&second);
        }
        assert!(
            margins_of(health, &slow).is_empty() && margins_of(health, &other).is_empty(),
            "a pause between the replies of a pair settles no race"
        );

        // What the relayer's own races say: a margin of 50 ms. Then it dies, and its first-spent SURBs
        // stay out for a second -- far short of the pause, long past its margin.
        settled_since(health, slow, ago(Duration::from_secs(10))?, Duration::from_millis(50));
        open_since(health, slow, MIN_RACES as u8, ago(Duration::from_secs(1))?);
        assert_eq!(
            vec![slow],
            judged_dead(&health.refresh(4)),
            "overdue after its normal margin, not after the pause"
        );
        Ok(())
    }

    /// After the replier drained old SURBs, round trips include a minute in its store; the bar must
    /// stay at the margins, which that wait does not reach.
    #[test]
    fn time_waited_in_the_repliers_store_should_not_raise_the_bar_for_a_black_hole() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        for _ in 0..MIN_RACES {
            health.record(
                relayer,
                Race {
                    at: ago(Duration::from_secs(10))?,
                    margin: jitter(0).as_secs_f64(),
                    winning_round_trip: 54.0,
                },
            );
        }
        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(1))?);
        health.record_reply();

        assert_eq!(vec![relayer], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// Three first-spent replies lost at random, then the replier's stream pauses: nothing is home for
    /// anybody, so nothing is overdue however long they stay out, and no verdict follows. When the
    /// stream resumes through another relayer the same three are overdue, and now it is a verdict.
    #[test]
    fn three_lost_replies_and_a_pause_must_not_make_a_dead_verdict() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let victim = key();
        settled_since(
            &health,
            victim,
            ago(Duration::from_secs(10))?,
            Duration::from_millis(50),
        );
        open_since(&health, victim, MIN_RACES as u8, ago(Duration::from_secs(5))?);

        assert!(
            judged_dead(&health.refresh(4)).is_empty() && !health.is_dead(&victim),
            "five seconds of silence with nothing home anywhere is a pause, not a verdict"
        );

        health.record_reply();
        assert_eq!(
            vec![victim],
            judged_dead(&health.refresh(4)),
            "a reply home through another relayer after they fell due makes them overdue"
        );
        Ok(())
    }

    /// A relayer that never settled a race has no margin of its own, and under the first-spent rule
    /// races settle only in the abnormal order, so a clean history is common. It is judged against the
    /// bar of the best-measured relayer rather than escaping every verdict.
    #[test]
    fn a_relayer_with_a_clean_history_can_still_be_judged_dead() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [measured, newcomer] = [(); 2].map(|_| key());
        settled_since(
            &health,
            measured,
            ago(Duration::from_secs(10))?,
            Duration::from_millis(100),
        );
        open_since(&health, newcomer, MIN_RACES as u8, ago(Duration::from_secs(1))?);
        health.record_reply();

        assert_eq!(vec![newcomer], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// A relayer's own expired races are booked as lost, at the moment they expire. They are not replies
    /// that came home, so they must not make the next overdue replies look as if something settled
    /// since.
    #[test]
    fn expired_open_races_must_not_mask_a_black_hole() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let [relayer, measured] = [(); 2].map(|_| key());
        settled_since(
            &health,
            relayer,
            ago(Duration::from_secs(70))?,
            Duration::from_millis(50),
        );
        // Booking the expired races as lost also shortens the relayer's own memory to its few latest
        // races, and the settled ones fall out of it. Its bar is then the best-measured relayer's,
        // which is what the second verdict is made against.
        settled_since(
            &health,
            measured,
            ago(Duration::from_secs(10))?,
            Duration::from_millis(50),
        );
        open_since(
            &health,
            relayer,
            MIN_RACES as u8,
            ago(PENDING_SURB_TTL + Duration::from_secs(5))?,
        );
        health.record_reply();
        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "the races that expired are booked as lost, none is open any more"
        );
        assert_eq!(0, open_races_of(&health, &relayer));

        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(1))?);
        health.record_reply();
        assert_eq!(
            vec![relayer],
            judged_dead(&health.refresh(4)),
            "three more overdue replies, with the network delivering, are a verdict however the earlier ones ended"
        );
        Ok(())
    }

    /// With no margin history anywhere there is no bar to call a reply overdue by.
    #[test]
    fn without_any_margin_history_anywhere_nothing_is_judged_dead() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayer = key();
        open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();

        assert!(judged_dead(&health.refresh(4)).is_empty());
        assert!(!health.is_dead(&relayer));
        Ok(())
    }

    /// Every return relayer silent at once is no verdict on any one of them.
    #[test]
    fn a_total_return_outage_judges_no_relayer_dead() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let relayers = [(); 3].map(|_| key());
        for relayer in relayers {
            settled_since(
                &health,
                relayer,
                ago(Duration::from_secs(10))?,
                Duration::from_millis(50),
            );
            open_since(&health, relayer, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        }

        assert!(judged_dead(&health.refresh(4)).is_empty());
        assert!(relayers.iter().all(|relayer| !health.is_dead(relayer)));
        Ok(())
    }

    /// A reply home before a race fell due says nothing about it: the corroboration has to come from
    /// after its grace ran out.
    #[test]
    fn a_reply_home_before_a_race_fell_due_does_not_corroborate_it() -> anyhow::Result<()> {
        let mut health = RelayerHealth::default();
        health.last_reply.epoch = ago(Duration::from_secs(30))?;
        let victim = key();
        settled_since(
            &health,
            victim,
            ago(Duration::from_secs(10))?,
            Duration::from_millis(50),
        );
        open_since(&health, victim, MIN_RACES as u8, ago(Duration::from_secs(5))?);

        health.record_reply_at(ago(Duration::from_secs(7))?);
        assert!(
            judged_dead(&health.refresh(4)).is_empty(),
            "the last reply home predates the races, so nothing was delivering while they were out"
        );

        health.record_reply_at(ago(Duration::from_secs(2))?);
        assert_eq!(vec![victim], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// Two healthy relayers trading races by equal jitter both way stay at full health.
    #[test]
    fn symmetric_jitter_should_cost_neither_relayer() {
        let health = RelayerHealth::default();
        let [a, b] = [(); 2].map(|_| key());
        for i in 0..20 {
            let (later, earlier) = if i % 2 == 0 { (a, b) } else { (b, a) };
            health.record_race(
                &leg(&[later]),
                surb_id(i as u8),
                &leg(&[earlier]),
                ROUND_TRIP,
                jitter(i),
            );
        }
        assert_eq!(vec![1.0, 1.0], health_after_flush(&health, &[a, b]));
    }

    #[test]
    fn replies_out_without_settled_races_should_not_make_a_black_hole() {
        let health = RelayerHealth::default();
        let relayer = key();
        open_since(&health, relayer, 5, Instant::now() - Duration::from_secs(5));

        for _ in 0..2 {
            assert!(judged_dead(&health.refresh(4)).is_empty());
        }
        assert!(!health.is_dead(&relayer));
    }

    #[test]
    fn surbs_should_race_their_neighbour_only_over_another_return_path() {
        let [a, b] = [(); 2].map(|_| key());
        let ids = [surb_id(1), surb_id(2), surb_id(3)];

        assert_eq!(
            vec![Some(ids[1]), Some(ids[0]), None],
            race_partners(&ids, &[leg(&[a]), leg(&[b]), leg(&[a])]),
            "the odd one out has no partner"
        );
        assert_eq!(
            vec![None, None],
            race_partners(&ids[..2], &[leg(&[a, b]), leg(&[a, b])]),
            "a path cannot race itself"
        );
        assert_eq!(
            vec![None, None],
            race_partners(&ids[..2], &[leg(&[]), leg(&[b])]),
            "a direct reply has no relayer to blame"
        );
    }

    /// Nothing assumes two SURBs per packet: more are raced in adjacent pairs.
    #[test]
    fn five_surbs_in_one_packet_should_race_in_adjacent_pairs() {
        let [a, b] = [(); 2].map(|_| key());
        let ids = [1, 2, 3, 4, 5].map(surb_id);
        assert_eq!(
            vec![Some(ids[1]), Some(ids[0]), Some(ids[3]), Some(ids[2]), None],
            race_partners(&ids, &[leg(&[a]), leg(&[b]), leg(&[b]), leg(&[a]), leg(&[a])])
        );
    }

    #[test]
    fn round_trip_paths_should_join_the_legs_at_the_destination() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];

        let paths = round_trip_paths(&path_slots_of(graph.clone()), &me, &[destination], &[me])
            .context("both nodes are in the graph")?;

        let me_slot = graph.path_slot(&me).context("self is in the graph")?;
        let dest_slot = graph.path_slot(&destination).context("destination is in the graph")?;

        // The forward leg starts at us and ends at the destination; the reply leg starts at that
        // same destination, which is what lets the graph credit the loop as one continuous walk.
        assert_eq!([me_slot, dest_slot, 0, 0, 0], paths.forward);
        assert_eq!([dest_slot, me_slot, 0, 0, 0], paths.reply);
        Ok(())
    }

    #[test]
    fn round_trip_paths_should_be_none_when_a_node_is_unknown_to_the_graph() {
        let (graph, me, _) = graph_with(0);
        let stranger = *OffchainKeypair::random().public();

        // Reporting an id built from a node the graph cannot place would credit whichever edges the
        // wrong slots happened to name.
        assert!(round_trip_paths(&path_slots_of(graph), &me, &[stranger], &[me]).is_none());
    }

    #[test]
    fn round_trip_paths_should_be_none_for_a_leg_too_long_to_identify() {
        let (graph, me, peers) = graph_with(5);
        let forward: Vec<_> = peers.clone();

        // A `PathId` holds five slots; a longer leg cannot be named without dropping hops.
        assert!(round_trip_paths(&path_slots_of(graph), &me, &forward, &[me]).is_none());
    }

    #[test]
    fn minting_a_surb_should_raise_an_expectation_over_the_legs_it_was_minted_on() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];
        let recorder = recorder(graph);

        let routing = ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: ValidatedPath::direct(destination, address()),
            return_paths: vec![ValidatedPath::direct(me, address())],
        };

        recorder.on_minted(&routing, &[surb_id(1)]);

        let drained = recorder.registry.drain();
        assert_eq!(1, drained.len());
        let (_, expected, observed) = drained[0];
        assert_eq!(1, expected);
        assert_eq!(0, observed, "nothing has come back yet");
        Ok(())
    }

    #[test]
    fn a_reply_should_be_credited_to_the_legs_its_surb_was_minted_on() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];
        let recorder = recorder(graph);

        let routing = ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: ValidatedPath::direct(destination, address()),
            return_paths: vec![ValidatedPath::direct(me, address())],
        };

        recorder.on_minted(&routing, &[surb_id(1)]);
        recorder.on_replied(&surb_id(1));

        let drained = recorder.registry.drain();
        assert_eq!(1, drained.len());
        let (_, expected, observed) = drained[0];
        assert_eq!((1, 1), (expected, observed));
        Ok(())
    }

    #[test]
    fn a_surb_should_only_be_credited_once() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];
        let recorder = recorder(graph);

        let routing = ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: ValidatedPath::direct(destination, address()),
            return_paths: vec![ValidatedPath::direct(me, address())],
        };

        recorder.on_minted(&routing, &[surb_id(1)]);
        recorder.on_replied(&surb_id(1));
        // A SURB is single-use; a second reply on it cannot be genuine, and counting it would push
        // the delivery ratio above what was actually expected.
        recorder.on_replied(&surb_id(1));

        let (_, expected, observed) = recorder.registry.drain()[0];
        assert_eq!((1, 1), (expected, observed));
        Ok(())
    }

    #[test]
    fn flushing_should_leave_nothing_behind_to_report_twice() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];
        let recorder = recorder(graph.clone());

        let routing = ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: ValidatedPath::direct(destination, address()),
            return_paths: vec![ValidatedPath::direct(me, address())],
        };
        recorder.on_minted(&routing, &[surb_id(1)]);
        recorder.on_replied(&surb_id(1));

        flush_into(&recorder.registry, &graph, 0);

        // Counts belong to the interval that produced them; carrying them into the next flush would
        // keep reporting a round-trip that happened once as though it kept happening.
        assert!(recorder.registry.drain().is_empty());
        Ok(())
    }

    #[test]
    fn an_idle_flush_should_log_nothing_at_info() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];

        let idle = Arc::new(InfoCounter::default());
        tracing::subscriber::with_default(idle.clone(), || {
            flush_into(&SurbRoundTripRegistry::default(), &graph, 0)
        });
        assert_eq!(0, idle.infos.load(Ordering::Relaxed), "nothing was minted or replied");

        let recorder = recorder(graph.clone());
        recorder.on_minted(
            &ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(destination, address()),
                return_paths: vec![ValidatedPath::direct(me, address())],
            },
            &[surb_id(1)],
        );
        let busy = Arc::new(InfoCounter::default());
        tracing::subscriber::with_default(busy.clone(), || flush_into(&recorder.registry, &graph, 0));
        assert_eq!(
            1,
            busy.infos.load(Ordering::Relaxed),
            "one summary line for the interval"
        );
        Ok(())
    }

    #[test]
    /// Keep routine mint and path-pair traffic out of DEBUG while retaining aggregate INFO logs.
    fn routine_surb_traffic_should_not_emit_debug_per_mint_or_pair() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let recorder = recorder(graph.clone());
        let logs = Arc::new(InfoCounter::default());
        tracing::subscriber::with_default(logs.clone(), || {
            for _ in 0..1000 {
                recorder.on_minted(
                    &ResolvedTransportRouting::Forward {
                        pseudonym: HoprPseudonym::random(),
                        forward_path: ValidatedPath::direct(peers[0], address()),
                        return_paths: vec![ValidatedPath::direct(me, address())],
                    },
                    &[surb_id(1)],
                );
                recorder.on_replied(&surb_id(1));
            }
            flush_into(&recorder.registry, &graph, 0);
        });
        assert_eq!(logs.debugs.load(Ordering::Relaxed), 0);
        assert_eq!(logs.infos.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// Counts INFO events; `enabled` is always true so the logging macros' bodies actually run.
    #[derive(Default)]
    struct InfoCounter {
        infos: AtomicU64,
        debugs: AtomicU64,
    }

    impl tracing::Subscriber for InfoCounter {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        /// Count aggregate INFO records and SURB-specific DEBUG records independently.
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::INFO {
                self.infos.fetch_add(1, Ordering::Relaxed);
            }
            if *event.metadata().level() == tracing::Level::DEBUG
                && event.metadata().target() == "hopr_transport::protocol::surb_telemetry"
            {
                self.debugs.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn a_reply_should_be_credited_when_the_halves_are_separate_instances() -> anyhow::Result<()> {
        // Regression: the pipeline wraps the encoder and the decoder in *separate* instances, so a
        // pending map built per-instance leaves every lookup missing and silently discards the
        // entire observation side. Every other test here drives one instance and cannot see it.
        let (graph, me, peers) = graph_with(1);
        let destination = peers[0];
        let registry = SurbRoundTripRegistry::default();

        let minting = SurbTelemetryCodec::new((), me, path_slots_of(graph.clone()), registry.clone());
        let observing = SurbTelemetryCodec::new((), me, path_slots_of(graph), registry.clone());

        minting.on_minted(
            &ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(destination, address()),
                return_paths: vec![ValidatedPath::direct(me, address())],
            },
            &[surb_id(1)],
        );
        observing.on_replied(&surb_id(1));

        let (_, expected, observed) = registry.drain()[0];
        assert_eq!(
            (1, 1),
            (expected, observed),
            "the reply must reach the legs the mint recorded"
        );
        Ok(())
    }

    #[test]
    fn a_reply_on_a_surb_we_never_minted_should_be_ignored() {
        let (graph, ..) = graph_with(1);
        let recorder = recorder(graph);

        recorder.on_replied(&surb_id(9));

        assert!(recorder.registry.drain().is_empty());
    }

    /// A verdict reaches the graph in the flush it is made, but the stock is touched only at the next
    /// flush, and only if the relayer is still dead then.
    #[test]
    fn a_verdict_must_hold_for_a_second_flush_before_the_stock_is_touched() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [dead, other] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        settled_since(
            &health,
            other,
            ago(Duration::from_secs(10))?,
            Duration::from_millis(100),
        );
        open_since(&health, dead, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        health.record_reply();

        assert_eq!(vec![dead], judged_dead(&health.refresh(4)), "the verdict is made");
        assert!(health.is_dead(&dead));
        assert!(
            registry.write_off_dead().is_empty() && registry.pending.get(&surb_id(1)).is_some(),
            "nothing is written off or bumped in the flush of the verdict"
        );

        confirm_verdicts(&health);
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the next flush finds the relayer still dead and acts"
        );
        assert!(registry.pending.get(&surb_id(1)).is_none());
        Ok(())
    }

    /// The slowest relayer of a fresh session is judged against a bar borrowed from the fastest and
    /// revived by its own late replies a moment later. That verdict must not cost the session a wipe.
    #[test]
    fn a_verdict_revived_before_the_second_flush_costs_no_wipe() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [slow, fast] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[slow], None, 0));
        settled_since(&health, fast, ago(Duration::from_secs(10))?, Duration::from_millis(50));
        open_since(&health, slow, MIN_RACES as u8, ago(Duration::from_millis(500))?);
        health.record_reply();

        assert_eq!(vec![slow], judged_dead(&health.refresh(4)));
        assert!(registry.write_off_dead().is_empty(), "not acted on yet");

        // Its late replies come home before the next flush. Their SURBs are older than the verdict, but it
        // is not confirmed yet, so they still revive it.
        health.revive_by_reply(&[Some(slow), None, None, None, None], ago(Duration::from_millis(500))?);
        assert!(!health.is_known_dead(&slow));
        confirm_verdicts(&health);
        assert!(
            registry.write_off_dead().is_empty(),
            "revived in time: no write-off, no bump"
        );
        assert!(registry.pending.get(&surb_id(1)).is_some());
        assert!(registry.invalid().is_empty());
        Ok(())
    }

    /// A reply home through a relayer revives it for good: the overdue races its earlier replies left
    /// open are not a black hole any more once a reply has come home through it after them, whether
    /// or not that reply settled a race.
    #[test]
    fn a_relayer_revived_by_a_reply_should_stay_alive_at_the_next_flush() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let [slow, fast] = [(); 2].map(|_| key());
        settled_since(&health, fast, ago(Duration::from_secs(10))?, Duration::from_millis(50));
        for seed in 1..=3u8 {
            registry
                .pending
                .insert(surb_id(seed), pending_to(&[slow], Some(surb_id(100 + seed)), 0));
            health.open_race(&leg(&[slow]), surb_id(seed), &leg(&[fast]), ROUND_TRIP);
        }
        backdate_open(&health, slow, ago(Duration::from_millis(500))?);
        health.record_reply();
        health.refresh(4);
        anyhow::ensure!(health.is_dead(&slow), "a black hole is judged dead");

        // A reply in the normal order through it: it settles nothing, but it came home.
        registry.pending.insert(surb_id(50), pending_to(&[slow], None, 0));
        recorder.on_replied(&surb_id(50));
        assert!(!health.is_known_dead(&slow), "revived by the reply");
        health.refresh(4);
        assert!(
            !health.is_known_dead(&slow),
            "the races left open before the reply are not a black hole after it"
        );
        assert!(
            registry.write_off_dead().is_empty(),
            "and nothing is written off or advanced"
        );
        Ok(())
    }

    /// Each overdue race is judged on its own: a reply that came home through the relayer after one
    /// old race fell due answers that race, not the ones that fell due after the reply. One stale race
    /// left open by a reply lost at random must not hold back the verdict on a relayer that has since
    /// gone silent until that race expires.
    #[test]
    fn a_stale_overdue_race_should_not_hold_back_the_verdict_on_a_relayer_gone_silent() -> anyhow::Result<()> {
        let health = RelayerHealth::default();
        let silent = key();
        settled_since(&health, silent, ago(Duration::from_secs(40))?, jitter(0));
        // A reply lost at random long ago; its race stays open until a SURB is forgotten.
        let stale = ago(Duration::from_secs(50))?;
        if let Some(mut history) = health.relayers.get_mut(&silent) {
            history.open.insert(
                surb_id(100),
                Race {
                    at: stale,
                    margin: 0.0,
                    winning_round_trip: ROUND_TRIP.as_secs_f64(),
                },
            );
            history.open_legs.insert(surb_id(100), (leg(&[silent]), 0));
            // The relayer delivered after that, over the same hop, then went silent.
            history
                .last_home
                .insert(Hop::FromReplier, ago(Duration::from_secs(20))?);
        }
        open_since(&health, silent, MIN_RACES as u8, ago(Duration::from_secs(5))?);
        // Others are delivering meanwhile.
        health.record_reply();

        assert_eq!(vec![silent], judged_dead(&health.refresh(4)));
        Ok(())
    }

    /// A verdict that is gone at the flush meant to confirm it never held: it is withdrawn, not put on
    /// probation, and it costs the session neither a write-off nor a SURB generation advance.
    #[test]
    fn a_verdict_that_lapses_before_it_is_confirmed_should_be_withdrawn() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [slow, fast] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[slow], None, 0));
        settled_since(&health, fast, ago(Duration::from_secs(10))?, Duration::from_millis(50));
        open_since(&health, slow, MIN_RACES as u8, ago(Duration::from_millis(500))?);
        health.record_reply();
        assert_eq!(vec![slow], judged_dead(&health.refresh(4)));
        assert!(
            registry.write_off_dead().is_empty(),
            "not acted on in the flush of the verdict"
        );

        // The borrowed bar rises past the age of its open races: no longer a black hole.
        settled_since(&health, fast, Instant::now(), Duration::from_secs(3));
        health.refresh(4);
        assert!(!health.is_known_dead(&slow), "withdrawn, neither dead nor on probation");
        assert!(
            registry.write_off_dead().is_empty(),
            "and nothing is written off or advanced"
        );
        assert!(
            registry.pending.get(&surb_id(1)).is_some(),
            "its SURB is still expected back"
        );
        Ok(())
    }

    /// A second relayer confirmed a flush after a bump finds the stock it ran through wiped already:
    /// the SURBs minted before the bump are not a reason to advance again. SURBs minted through it
    /// since are, because the counterparty holds them now.
    #[test]
    fn a_second_relayer_confirmed_after_a_bump_should_not_bump_for_the_wiped_stock() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [first, second] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[first], None, 0));
        registry.pending.insert(surb_id(2), pending_to(&[second], None, 0));
        judge_dead(&health, first);
        health.mark_dead(second);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the first bump");

        confirm_verdicts(&health);
        assert!(
            registry.write_off_dead().is_empty(),
            "the second relayer's SURB went with the first wipe"
        );

        registry.pending.insert(surb_id(3), pending_to(&[second], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "the wipe settled the second relayer too: a SURB through it minted since is written off, not a reason to \
             drop the counterparty's fresh stock again"
        );
        assert_eq!(HashMap::from([(*SESSION, (1, 1.0))]), registry.invalid());
    }

    /// A wipe takes the Session's pending SURBs, but the counterparty spends its old stock until the
    /// new generation reaches it. A reply on a wiped SURB still proves its relayers alive: a relayer
    /// judged dead in the same flush, whose verdict is not confirmed yet, is revived by it instead of
    /// being confirmed at the next flush and put on probation.
    #[test]
    fn a_reply_on_a_wiped_surb_should_revive_a_relayer_judged_in_the_same_flush() {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let [dead, straggler] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        registry.pending.insert(surb_id(2), pending_to(&[straggler], None, 0));
        judge_dead(&health, dead);
        health.mark_dead(straggler);
        assert_eq!(
            vec![*SESSION],
            registry.write_off_dead(),
            "the confirmed verdict wipes the stock"
        );
        assert!(
            registry.pending.get(&surb_id(2)).is_none(),
            "the straggler's SURB went with the wipe"
        );

        recorder.on_replied(&surb_id(2));
        assert!(
            !health.is_known_dead(&straggler),
            "a reply on a wiped SURB revives the relayer it came home through"
        );
        assert!(health.is_known_dead(&dead), "and only that one");
    }

    /// A stalling relayer goes on delivering the replies its verdict judged overdue, late. Once the
    /// verdict is acted on they are what it was about, not proof that it ended: a reply on a SURB minted
    /// before the verdict neither revives the relayer nor counts as it coming home, whether the SURB was
    /// still pending or written off already. One that settles a race, which only a still-pending SURB can,
    /// still answers the relayer's overdue races through that race (hoprnet#8679). A reply on a SURB minted
    /// after the verdict revives it.
    #[rstest::rstest]
    #[case::still_pending(false)]
    #[case::written_off(true)]
    fn a_late_reply_should_not_revive_a_relayer_once_its_verdict_is_confirmed(
        #[case] written_off_first: bool,
    ) -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let [stalled, reference] = [(); 2].map(|_| key());
        // The bar the stalled relayer borrows, so that its overdue replies keep it a black hole.
        settled_since(&health, reference, ago(Duration::from_secs(10))?, jitter(0));
        open_since(&health, stalled, MIN_RACES as u8, ago(Duration::from_secs(2))?);
        let mut late = pending_to(&[stalled], None, 0);
        late.minted_at = ago(Duration::from_secs(2))?;
        registry.pending.insert(surb_id(1), late);
        health.mark_dead(stalled);
        confirm_verdicts(&health);
        if written_off_first {
            registry.write_off_dead();
            assert!(
                registry.pending.get(&surb_id(1)).is_none(),
                "written off with the verdict"
            );
        }

        recorder.on_replied(&surb_id(1));
        assert!(
            health.is_dead(&stalled),
            "a reply on a SURB minted before the confirmed verdict does not revive it"
        );
        assert!(
            health
                .relayers
                .get(&stalled)
                .is_none_or(|history| history.last_home.is_empty()),
            "nor does it answer the races the verdict was about"
        );
        health.record_reply();
        health.refresh(4);
        assert!(
            health.is_dead(&stalled),
            "so the verdict still stands at the next flush"
        );

        registry.pending.insert(surb_id(2), pending_to(&[stalled], None, 0));
        recorder.on_replied(&surb_id(2));
        assert!(
            !health.is_known_dead(&stalled),
            "a reply on a SURB minted after the verdict revives it"
        );
        Ok(())
    }

    /// What a cluster run showed: three relayers judged dead around one flush, the session bumped once
    /// the first verdict held, all three lapsing into probation a minute later, and then one exploring
    /// probe through a relayer the first wipe had not recorded. That probe advanced the generation a
    /// second time, the Exit dropped a stock of about 6900 SURBs it had just refilled, and the Entry's
    /// believed level overshot to 3.6 x its target. A probe through a relayer the wipe already covered
    /// is written off; it does not wipe the stock again.
    #[test]
    fn a_probe_through_a_relayer_the_wipe_covered_should_not_bump_again_after_it_lapses() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [first, second, third] = [(); 3].map(|_| key());
        registry.pending.insert(surb_id(1), pending_to(&[first], None, 0));
        judge_dead(&health, first);
        health.mark_dead(second);
        health.mark_dead(third);
        assert_eq!(vec![*SESSION], registry.write_off_dead(), "the one bump");

        confirm_verdicts(&health);
        // The verdicts lapse into probation.
        for relayer in [first, second, third] {
            health.dead.remove(&relayer);
            health.probation.insert(relayer);
        }
        registry.pending.insert(surb_id(2), pending_to(&[third], None, 0));
        assert!(
            registry.write_off_dead().is_empty(),
            "a probe through a relayer the wipe covered must not advance the generation again"
        );
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "it is written off"
        );
    }

    /// A written-off SURB counts as held by the counterparty only until it has spent it: the count of a
    /// relayer that stays on probation does not grow for good.
    #[test]
    fn write_offs_should_age_out_once_the_counterparty_has_spent_them() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        // On probation, with the death it lapsed from: a relayer is known dead only with one.
        health.known_dead_since.insert(dead, Instant::now());
        health.probation.insert(dead);
        // Bumped already in this death, so the write-off is all that happens.
        registry.bumped.insert((*SESSION, dead), Instant::now());
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        assert!(registry.write_off_dead().is_empty());
        assert_eq!(HashMap::from([(*SESSION, (1, 1.0))]), registry.invalid());

        for mut session in registry.written_off.iter_mut() {
            for written_off_at in session.values_mut() {
                for write_off in written_off_at.iter_mut() {
                    write_off.at = ago(WRITE_OFF_HORIZON + Duration::from_secs(1))?;
                }
            }
        }
        assert!(registry.write_off_dead().is_empty());
        assert!(
            registry.invalid().is_empty(),
            "spent by the counterparty since, it is no longer counted"
        );
        Ok(())
    }
    #[test]
    /// Allow observer re-entry after the destination map guard has been released.
    fn observed_callback_can_access_the_destination_without_a_held_guard() {
        let (_, _, peers) = graph_with(1);
        let destination = peers[0];
        let paths = ForwardAndReturnPath {
            forward: [0; 5],
            reply: [0; 5],
        };
        let registry = SurbRoundTripRegistry::default();
        registry.record_minted(paths, 3, destination);
        let destinations = registry.destinations.clone();
        let calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let registry = registry.with_observer(Arc::new({
            let calls = calls.clone();
            move |event| {
                // A nonblocking write detects the regression without hanging the test runner.
                assert!(matches!(
                    destinations.try_get_mut(&paths),
                    dashmap::try_result::TryResult::Present(_)
                ));
                assert!(matches!(
                    event,
                    TransportEvent::Surb {
                        minted: 0,
                        returned: 2,
                        ..
                    }
                ));
                calls.fetch_add(1, Ordering::Relaxed);
            }
        }));
        registry.record_observed(paths, 2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(registry.drain(), vec![(paths, 3, 2)]);
    }

    #[test]
    /// Retain aggregate reply counts for unknown destinations without inventing observer identities.
    fn observing_an_unknown_destination_keeps_counts_without_notifying() {
        let paths = ForwardAndReturnPath {
            forward: [0; 5],
            reply: [0; 5],
        };
        let registry = SurbRoundTripRegistry::default().with_observer(Arc::new(|_| {
            panic!("unknown destinations must not notify the observer");
        }));
        registry.record_observed(paths, 2);
        assert_eq!(registry.drain(), vec![(paths, 0, 2)]);
    }

    #[test]
    /// Keep observer counts independent of graph drains and count each matched reply only once.
    fn observed_surb_counts_are_independent_of_graph_drains_and_duplicate_replies() -> anyhow::Result<()> {
        let (graph, me, peers) = graph_with(1);
        let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut recorder = recorder(graph);
        recorder.registry = recorder.registry.with_observer(Arc::new({
            let events = events.clone();
            move |event| events.lock().push(event)
        }));
        let surbs = |events: &mut Vec<TransportEvent>| -> (u64, u64, Vec<OffchainPublicKey>) {
            events
                .drain(..)
                .fold((0, 0, Vec::new()), |(m, r, mut d), event| match event {
                    TransportEvent::Surb {
                        destination,
                        minted,
                        returned,
                        ..
                    } => {
                        d.push(destination);
                        (m + minted, r + returned, d)
                    }
                    _ => (m, r, d),
                })
        };
        recorder.on_minted(
            &ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(peers[0], address()),
                return_paths: vec![ValidatedPath::direct(me, address())],
            },
            &[surb_id(1)],
        );
        let (minted, returned, _) = surbs(&mut events.lock());
        assert_eq!((minted, returned), (1, 0));
        assert_eq!(recorder.registry.drain().len(), 1);
        recorder.on_replied(&surb_id(1));
        recorder.on_replied(&surb_id(1));
        assert_eq!(recorder.registry.drain().len(), 1);
        let (minted, returned, destinations) = surbs(&mut events.lock());
        assert_eq!((minted, returned), (0, 1), "a duplicate reply is not counted twice");
        assert_eq!(destinations, vec![peers[0]]);
        Ok(())
    }

    /// A SURB id with room for more records than `surb_id`'s 256.
    fn wide_id(n: u32) -> HoprSurbId {
        let mut id = [0u8; SURB_ID_SIZE];
        id[..size_of::<u32>()].copy_from_slice(&n.to_le_bytes());
        id
    }

    const SEED: u64 = 0x5EED;

    /// The regression of hoprnet#8624: under moka's default TinyLFU admission every pending key has a
    /// frequency of about one, so a full map silently refuses the newest record. The record it refuses
    /// settles no race and is never written off, so its Session is never reported for a generation bump.
    #[test]
    fn a_full_pending_map_should_keep_the_newest_record() {
        let registry = SurbRoundTripRegistry::with_records(64, SEED);
        // More mints than the map can hold, each a distinct SURB, the way one Session's FIFO stock
        // arrives. The newest is the last to be spent, so its reply comes home last and its record is
        // the one that has to survive.
        for seed in 0..=64u8 {
            registry.remember(surb_id(seed), pending_to(&[], None, 0));
        }

        assert!(
            registry.pending.contains_key(&surb_id(64)),
            "the newest record must be admitted, not refused as TinyLFU would"
        );
        assert_eq!(64, registry.pending.len(), "the map stays at capacity");
        assert_eq!(
            1,
            registry.take_pending_lost(),
            "the 65th mint into a 64-record map evicts exactly one record, and it is counted"
        );
    }

    /// What the plain least-recently-used policy of the first fix did to a Session whose replies wait
    /// long: once the outstanding SURBs exceeded the map, every record whose reply took longer than
    /// `capacity / mint rate` was evicted just before its reply, so that Session matched none, kept no
    /// race evidence and, having no record left at a verdict, was never advanced. Random eviction is
    /// memoryless: a record survives its wait with probability falling exponentially with the evicting
    /// mints in it, so a longer wait loses more but no Session drops to zero. Sessions that wait alike
    /// lose alike, about 9 % at 1.05x and 80 % at 2x; unequal waits lose unequally, as the simulation
    /// below shows (0.94 busy against 0.83 quiet at 1.05x, 0.32 against 0.03 at 2x).
    ///
    /// Shaped like the real thing in steady state: one SURB is minted per tick, a busy Session getting
    /// seven in eight with a short wait and a quiet one the rest with a long wait, and each reply comes
    /// home that long after its mint, so SURBs are spent oldest first. The map is overloaded by the
    /// stated factor, outstanding SURBs over capacity.
    #[test]
    fn under_overload_no_session_should_lose_all_its_replies() {
        const CAPACITY: u32 = 2_000;
        /// How many times longer the quiet Session's replies wait than the busy one's.
        const QUIET_WAIT_FACTOR: u32 = 3;
        /// One mint in this many is the quiet Session's.
        const QUIET_EVERY: u32 = 8;

        for (overload, min_busy, min_quiet) in [(1.05, 0.7, 0.5), (2.0, 0.1, 0.01)] {
            let registry = SurbRoundTripRegistry::with_records(CAPACITY as usize, SEED);
            let [busy, quiet] = [(); 2].map(|_| HoprPseudonym::random());
            // Outstanding = busy share × busy wait + quiet share × quiet wait = overload × capacity.
            let busy_share = f64::from(QUIET_EVERY - 1) / f64::from(QUIET_EVERY);
            let quiet_share = 1.0 / f64::from(QUIET_EVERY);
            let busy_wait =
                (overload * f64::from(CAPACITY) / (busy_share + quiet_share * f64::from(QUIET_WAIT_FACTOR))) as u32;
            let quiet_wait = QUIET_WAIT_FACTOR * busy_wait;
            let is_quiet = |tick: u32| tick.is_multiple_of(QUIET_EVERY);

            let [mut busy_matched, mut busy_total, mut quiet_matched, mut quiet_total] = [0u32; 4];
            // Long enough for the quiet Session's oldest replies to be measured many times over.
            for tick in 0..20 * quiet_wait {
                let session = if is_quiet(tick) { quiet } else { busy };
                registry.remember(
                    wide_id(tick),
                    PendingSurb {
                        exit_tag: 0,
                        pseudonym: session,
                        ..pending_to(&[], None, 0)
                    },
                );
                // The replies due now: the SURB each Session minted its wait ago.
                for (wait, quiet_session) in [(busy_wait, false), (quiet_wait, true)] {
                    let Some(minted) = tick
                        .checked_sub(wait)
                        .filter(|minted| is_quiet(*minted) == quiet_session)
                    else {
                        continue;
                    };
                    let matched = registry.pending.remove(&wide_id(minted)).is_some();
                    // Measured once the map has settled.
                    if tick >= 4 * quiet_wait {
                        let (matches, total) = if quiet_session {
                            (&mut quiet_matched, &mut quiet_total)
                        } else {
                            (&mut busy_matched, &mut busy_total)
                        };
                        *matches += u32::from(matched);
                        *total += 1;
                    }
                }
            }

            let (busy_rate, quiet_rate) = (
                f64::from(busy_matched) / f64::from(busy_total),
                f64::from(quiet_matched) / f64::from(quiet_total),
            );
            assert!(
                busy_rate >= min_busy,
                "at {overload}x the busy Session matched {busy_rate:.3} of its replies"
            );
            assert!(
                quiet_rate >= min_quiet,
                "at {overload}x the Session with the long wait matched {quiet_rate:.3} of its replies, which an \
                 eviction by age would take to zero"
            );
        }
    }

    /// Hoprnet#8624's second guarantee under overload: a quiet Session that holds SURBs through a relayer
    /// still has some of them recorded when the relayer is judged dead, so it is reached and advanced.
    /// Evicting by age, the busy Sessions' mints would have pushed every record of the quiet one out long
    /// before.
    #[test]
    fn a_quiet_session_holding_surbs_through_a_dead_relayer_should_be_reached_under_overload() {
        const CAPACITY: u32 = 2_000;
        const QUIET_STOCK: u32 = 500;
        // Outstanding SURBs, over capacity, from the busy Session's wait alone.
        const OVERLOAD: u32 = 2;

        let registry = SurbRoundTripRegistry::with_records(CAPACITY as usize, SEED);
        let [quiet, busy] = [(); 2].map(|_| HoprPseudonym::random());
        let [dead, alive] = [(); 2].map(|_| key());

        // The quiet Session minted its stock early, through the relayer that is about to die, and has
        // minted nothing since.
        for n in 0..QUIET_STOCK {
            registry.remember(
                wide_id(n),
                PendingSurb {
                    exit_tag: 0,
                    pseudonym: quiet,
                    ..pending_to(&[dead], None, 0)
                },
            );
        }
        // The busy Sessions mint one SURB a tick, over a healthy relayer, and each is spent after the
        // wait that overloads the map; the quiet stock is several times as old as the map's turnover.
        let wait = OVERLOAD * CAPACITY;
        for tick in 0..4 * CAPACITY {
            registry.remember(
                wide_id(QUIET_STOCK + tick),
                PendingSurb {
                    exit_tag: 0,
                    pseudonym: busy,
                    ..pending_to(&[alive], None, 0)
                },
            );
            if let Some(minted) = tick.checked_sub(wait) {
                registry.pending.remove(&wide_id(QUIET_STOCK + minted));
            }
        }
        let mut held = 0;
        registry
            .pending
            .for_each(|_, pending| held += u32::from(pending.pseudonym == quiet));
        assert!(held > 0, "some of the quiet Session's stock must still be recorded");

        judge_dead(&registry.relayer_health, dead);
        assert_eq!(
            vec![quiet],
            registry.write_off_dead(),
            "the dead relayer reaches the quiet Session, and only it"
        );
    }

    /// A record inserted with room to spare is present, and nothing is lost: the capacity is a bound on
    /// what is outstanding, not a quota that drops records while the map has space.
    #[test]
    fn a_pending_record_should_not_be_refused_with_the_map_below_capacity() {
        let registry = SurbRoundTripRegistry::with_records(128, SEED);
        for seed in 0..100u8 {
            registry.remember(surb_id(seed), pending_to(&[], None, 0));
        }

        assert!(registry.pending.contains_key(&surb_id(0)), "the oldest is still there");
        assert!(registry.pending.contains_key(&surb_id(99)), "and so is the newest");
        assert_eq!(100, registry.pending.len());
        assert_eq!(0, registry.take_pending_lost(), "nothing was evicted to make room");
    }

    /// Eviction past capacity is not silent: every record the map could not hold is counted, so an
    /// undersized map is visible rather than settling races invisibly (hoprnet#8624), and what is counted
    /// is taken, so each call reports what was lost since the last.
    #[test]
    fn records_the_pending_map_cannot_hold_should_be_counted_and_taken() {
        let registry = SurbRoundTripRegistry::with_records(8, SEED);
        assert_eq!(0, registry.take_pending_lost());
        for seed in 0..32u8 {
            registry.remember(surb_id(seed), pending_to(&[], None, 0));
        }

        assert_eq!(
            24,
            registry.take_pending_lost(),
            "32 mints into an 8-record map leaves 24 records it could not hold"
        );
        assert_eq!(0, registry.take_pending_lost(), "and they are reported once");
    }

    /// A leg the written-off map could not hold is no loss of the pending map: the wipe or the write-off
    /// that put it there already settled what the counterparty held, and the metric tells an operator to
    /// raise the pending budget.
    #[test]
    fn a_written_off_leg_the_map_cannot_hold_should_not_count_as_lost() {
        let registry = SurbRoundTripRegistry::with_records(8, SEED);
        for seed in 0..32u8 {
            registry.remember_written_off(surb_id(seed), leg(&[]), Instant::now());
        }

        assert_eq!(8, registry.written_off_legs.len(), "the map holds what it can");
        assert_eq!(0, registry.take_pending_lost());
    }

    /// An evicted written-off leg's reply can no longer close the race it was out on, so the race goes
    /// with it, as a pending record's does.
    #[test]
    fn an_evicted_written_off_leg_should_not_leave_its_race_open() {
        let registry = SurbRoundTripRegistry::with_records(1, SEED);
        let health = registry.relayer_health();
        let [late, home] = [(); 2].map(|_| key());

        registry.remember_written_off(surb_id(1), leg(&[late]), Instant::now());
        registry.open_race(&leg(&[late]), surb_id(1), &leg(&[home]), ROUND_TRIP);
        assert_eq!(1, open_races_of(&health, &late));

        registry.remember_written_off(surb_id(2), leg(&[]), Instant::now());
        assert!(!registry.written_off_legs.contains_key(&surb_id(1)));
        assert_eq!(0, open_races_of(&health, &late));
    }

    /// The byte budget is clamped to what the config validator accepts, so a budget of zero, or a record
    /// count passed by mistake, can never leave the maps holding next to nothing (hoprnet#8624).
    #[test]
    fn a_budget_outside_the_accepted_range_should_be_clamped() {
        let capacity_of = |budget| {
            let registry = SurbRoundTripRegistry::with_budget(budget);
            (registry.pending.capacity(), registry.written_off_legs.capacity())
        };
        let floor = capacity_of(MINIMUM_PENDING_SURB_MAX_BYTES);
        assert_eq!(floor, capacity_of(0), "no budget is the floor");
        assert_eq!(
            floor,
            capacity_of(100_000),
            "a record count passed as bytes is the floor"
        );
        assert_eq!(floor, capacity_of(MINIMUM_PENDING_SURB_MAX_BYTES - 1));
        assert_eq!(
            floor,
            capacity_of(MINIMUM_PENDING_SURB_MAX_BYTES),
            "and the floor itself is honoured"
        );
        let ceiling = capacity_of(MAXIMUM_PENDING_SURB_MAX_BYTES);
        assert_eq!(ceiling, capacity_of(u64::MAX), "no budget is above the ceiling");
        assert!(ceiling.0 > floor.0 && ceiling.1 > floor.1);
    }

    /// Each map turns the budget into records by the cost of its own record, and holds at most as much
    /// memory as the budget by that cost; the floor never shrinks the maps below the fixed 100 000-record
    /// cap they replaced (hoprnet#8624).
    #[test]
    fn each_map_should_honour_the_byte_budget_by_its_own_record_cost() {
        use crate::protocol::surb_map::record_bytes;

        let budget = 64 * MINIMUM_PENDING_SURB_MAX_BYTES;
        let registry = SurbRoundTripRegistry::with_budget(budget);
        assert!(registry.pending.capacity() as u64 * record_bytes::<PendingSurb>() as u64 <= budget);
        assert!(
            registry.written_off_legs.capacity() as u64 * record_bytes::<(ReturnRelayers, Instant)>() as u64 <= budget
        );
        assert!(
            registry.written_off_legs.capacity() > 2 * registry.pending.capacity(),
            "a written-off leg is a fraction of a pending record, and is charged as one"
        );

        let floor = SurbRoundTripRegistry::with_budget(MINIMUM_PENDING_SURB_MAX_BYTES);
        assert!(
            floor.pending.capacity() >= 100_000,
            "the floor holds at least the old fixed cap: {}",
            floor.pending.capacity()
        );
        // `MINIMUM_PENDING_SURB_MAX_BYTES` documents about 143 000 records.
        assert!((140_000..=148_000).contains(&floor.pending.capacity()));
    }

    /// The budget the config carries is what production converts, and holds many deployed-size stocks
    /// per map, so the overflow the issue describes is fixed rather than merely re-floored.
    #[test]
    fn the_default_budget_should_hold_many_deployed_size_stocks() {
        use hopr_protocol_hopr::{DEFAULT_PENDING_SURB_MAX_BYTES, SurbStoreConfig};

        // The config default is the single source.
        assert_eq!(
            DEFAULT_PENDING_SURB_MAX_BYTES,
            SurbStoreConfig::default().pending_surb_max_bytes
        );
        /// SURBs a deployed Session's store holds.
        const DEPLOYED_STOCK: usize = 19_264;
        let registry = SurbRoundTripRegistry::with_budget(DEFAULT_PENDING_SURB_MAX_BYTES);
        // `DEFAULT_PENDING_SURB_MAX_BYTES` documents about 454 000 records, 23 stocks, per map.
        let records = registry.pending.capacity();
        assert!(
            (450_000..=458_000).contains(&records),
            "the default holds {records} records, not the ~454 000 documented"
        );
        assert_eq!(23, records / DEPLOYED_STOCK);
    }

    /// The default budget's floor is the config validator's minimum, so a configuration file carrying
    /// the smallest accepted budget is valid and is honoured as it is.
    #[test]
    fn the_validated_minimum_budget_should_be_accepted() {
        use hopr_protocol_hopr::SurbStoreConfig;
        use validator::Validate;

        let cfg = SurbStoreConfig {
            pending_surb_max_bytes: MINIMUM_PENDING_SURB_MAX_BYTES,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok(), "the floor is a valid configuration");
    }

    /// A record evicted after its partner came home takes the race it is out on with it. Its reply would
    /// find no record and settle nothing, so the race would expire as a loss of a relayer that may well
    /// have delivered it, and enough of them under sustained eviction would judge that relayer dead and
    /// wipe its Sessions' stock (hoprnet#8624).
    #[test]
    fn an_evicted_surb_should_not_leave_its_race_open() -> anyhow::Result<()> {
        const CAPACITY: usize = 8;
        let registry = SurbRoundTripRegistry::with_records(CAPACITY, SEED);
        let health = registry.relayer_health();
        let recorder = SurbTelemetryCodec::new((), key(), no_path_slots(), registry);
        let [late, home] = [(); 2].map(|_| key());

        // Two pairs whose second SURB comes home first: a race is open on each first SURB, both over
        // the same relayer.
        for (first, second) in [(1, 2), (3, 4)] {
            recorder
                .registry
                .remember(surb_id(first), pending_to(&[late], Some(surb_id(second)), 0));
            recorder
                .registry
                .remember(surb_id(second), pending_to(&[home], Some(surb_id(first)), 1));
            recorder.on_replied(&surb_id(second));
        }
        assert_eq!(2, open_races_of(&health, &late));

        // Newer mints fill the map and push records out at random, until one of the two is gone.
        let mut seed = 100u8;
        while recorder.registry.pending.contains_key(&surb_id(1)) && recorder.registry.pending.contains_key(&surb_id(3))
        {
            assert!(seed < 250, "no record of the pair was evicted");
            recorder.registry.remember(surb_id(seed), pending_to(&[], None, 0));
            seed += 1;
        }
        let evicted = [1, 3]
            .into_iter()
            .find(|first| !recorder.registry.pending.contains_key(&surb_id(*first)))
            .context("a record of the pair is gone")?;
        let kept: Vec<u8> = [1, 3]
            .into_iter()
            .filter(|first| recorder.registry.pending.contains_key(&surb_id(*first)))
            .collect();
        assert!(recorder.registry.take_pending_lost() > 0);
        assert_eq!(
            kept.len(),
            open_races_of(&health, &late),
            "the evicted record's race is discarded, the other stays open while its record does"
        );

        // The evicted SURB's reply comes home on nothing and books nothing against its relayer.
        recorder.on_replied(&surb_id(evicted));
        assert!(margins_of(&health, &late).is_empty());
        assert_eq!(kept.len(), open_races_of(&health, &late));
        Ok(())
    }

    /// A race opens after its SURB's record is updated, and the record can leave in between: evicted,
    /// finding no race yet to discard, or home, its reply finding none to settle. A race opened on a
    /// SURB gone from both maps is discarded as it opens; one on a SURB still pending, or written off in
    /// between, stays open as it would have had the record left after.
    #[test]
    fn a_race_opened_on_a_surb_already_gone_should_not_stay_open() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [late, home] = [(); 2].map(|_| key());

        registry.open_race(&leg(&[late]), surb_id(1), &leg(&[home]), ROUND_TRIP);
        assert_eq!(
            0,
            open_races_of(&health, &late),
            "gone from both maps: nothing can close it"
        );

        registry
            .pending
            .insert(surb_id(2), pending_to(&[late], Some(surb_id(3)), 0));
        registry.open_race(&leg(&[late]), surb_id(2), &leg(&[home]), ROUND_TRIP);
        assert_eq!(1, open_races_of(&health, &late), "still pending: its reply settles it");

        registry
            .written_off_legs
            .insert(surb_id(4), (leg(&[late]), Instant::now()));
        registry.open_race(&leg(&[late]), surb_id(4), &leg(&[home]), ROUND_TRIP);
        assert_eq!(
            2,
            open_races_of(&health, &late),
            "written off: kept, as when the write-off comes after"
        );
    }

    /// A reply on a SURB written off while a race was open on it closes that race: the reply is the only
    /// thing that can, and it is home. Left open, the race would be booked a minute later as a loss of
    /// relayers that just delivered, and a wipe moves a whole stock's legs to the written-off map,
    /// healthy relayers' included.
    ///
    /// Only for the relayers the reply is news about: a reply on a SURB minted before a confirmed verdict
    /// is no evidence for that relayer (see `RelayerHealth::is_fresh_for`), so its race stays open and is
    /// booked as lost, as that verdict intends, while a healthy relayer on the same leg has its race closed.
    #[rstest::rstest]
    #[case::minted_after_the_verdict(true)]
    #[case::minted_before_the_verdict(false)]
    fn the_reply_of_a_written_off_surb_should_close_the_open_races_it_is_news_about(
        #[case] minted_after_verdict: bool,
    ) -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let recorder = SurbTelemetryCodec::new((), key(), no_path_slots(), registry);
        let [healthy, dead, home] = [(); 3].map(|_| key());

        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_to(&[healthy, dead], Some(surb_id(2)), 0));
        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_to(&[home], Some(surb_id(1)), 1));
        recorder.on_replied(&surb_id(2));
        assert_eq!(1, open_races_of(&health, &healthy));
        assert_eq!(1, open_races_of(&health, &dead));

        // The verdict is confirmed, and the SURB written off with its Session's stock.
        judge_dead(&health, dead);
        let minted_at = if minted_after_verdict {
            Instant::now()
        } else {
            ago(Duration::from_secs(5))?
        };
        recorder
            .registry
            .remember_written_off(surb_id(1), leg(&[healthy, dead]), minted_at);
        recorder.registry.pending.remove(&surb_id(1));
        assert_eq!(1, open_races_of(&health, &healthy), "a written-off SURB keeps its race");

        recorder.on_replied(&surb_id(1));
        assert_eq!(
            0,
            open_races_of(&health, &healthy),
            "the healthy relayer delivered: its race is closed"
        );
        assert_eq!(
            usize::from(!minted_after_verdict),
            open_races_of(&health, &dead),
            "a stale reply is no news about the confirmed-dead relayer, so its race stays open"
        );
        assert!(margins_of(&health, &healthy).is_empty() && margins_of(&health, &dead).is_empty());
        Ok(())
    }

    /// The registry-level sequence: the first SURB of a pair is consumed, then the reply on the second
    /// finds no partner to update, so none is inserted and no race opens on it. It is sequential, so it
    /// would pass on the read-compute-insert update too; the regression for that concurrent re-insert is
    /// `a_record_removed_while_it_is_updated_should_never_come_back` in `surb_map.rs`.
    #[test]
    fn a_reply_after_its_partner_was_consumed_should_find_nothing_to_update() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let recorder = SurbTelemetryCodec::new((), key(), no_path_slots(), registry);
        let [late, home] = [(); 2].map(|_| key());

        recorder
            .registry
            .pending
            .insert(surb_id(1), pending_to(&[late], Some(surb_id(2)), 0));
        recorder
            .registry
            .pending
            .insert(surb_id(2), pending_to(&[home], Some(surb_id(1)), 1));
        recorder.on_replied(&surb_id(1));
        recorder.on_replied(&surb_id(2));

        assert!(
            !recorder.registry.pending.contains_key(&surb_id(1)),
            "consumed stays consumed"
        );
        assert!(recorder.registry.pending.is_empty());
        assert_eq!(0, open_races_of(&health, &late));
    }

    /// A verdict that reaches several sessions writes off exactly their pending SURBs, those through other relayers
    /// included, and keeps the SURBs of the sessions it did not reach.
    #[test]
    fn a_verdict_reaching_several_sessions_wipes_exactly_their_pending_surbs() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, alive] = [(); 2].map(|_| key());
        let (first, second, kept) = (*SESSION, HoprPseudonym::random(), HoprPseudonym::random());
        let surb = |session: HoprPseudonym, through: OffchainPublicKey| PendingSurb {
            pseudonym: session,
            ..pending_to(&[through], None, 0)
        };
        for (seed, session, through) in [
            (1, first, dead),
            (2, first, alive),
            (3, second, dead),
            (4, second, alive),
            (5, kept, alive),
        ] {
            registry.pending.insert(surb_id(seed), surb(session, through));
        }
        judge_dead(&registry.relayer_health, dead);

        assert_eq!(
            std::collections::HashSet::from([first, second]),
            registry.write_off_dead().into_iter().collect(),
            "the sessions with stock through the relayer are reached"
        );
        for seed in 1..=4 {
            assert!(
                !registry.pending.contains_key(&surb_id(seed)),
                "SURB {seed} of a reached session is written off"
            );
        }
        assert!(
            registry.pending.contains_key(&surb_id(5)),
            "the unreached session keeps its stock"
        );
    }

    /// A reply may revive the relayer while the write-off works through the stock it found. The
    /// verdict the stock was found under is then over, so none of it is written off: a probe, which
    /// is told from stock by the death the revival ended, would otherwise be taken for stock and
    /// wipe the whole generation of a Session the dead relayer never reached.
    ///
    /// Only a reply that is news about the relayer revives it (see `RelayerHealth::is_fresh_for`): one on
    /// a SURB minted after the verdict. A stale one, a late reply of the stall the verdict was about,
    /// does not, and the stock is written off as usual.
    #[rstest::rstest]
    #[case::fresh_reply_revives(true)]
    #[case::stale_reply_does_not(false)]
    fn a_relayer_revived_during_the_walk_should_reach_no_session(#[case] fresh: bool) -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let (stocked, unreached) = (*SESSION, HoprPseudonym::random());
        let dead = key();
        judge_dead(&health, dead);
        health.known_dead_since.insert(dead, ago(Duration::from_secs(2))?);
        registry.pending.insert(
            surb_id(1),
            PendingSurb {
                exit_tag: 0,
                minted_at: ago(Duration::from_secs(5))?,
                ..pending_to(&[dead], None, 0)
            },
        );
        registry.pending.insert(
            surb_id(2),
            PendingSurb {
                exit_tag: 0,
                pseudonym: unreached,
                ..pending_to(&[dead], None, 0)
            },
        );

        let stock = registry.dead_stock();
        assert_eq!(2, stock.len(), "both are found while the relayer is dead");
        let reply_minted_at = if fresh {
            Instant::now()
        } else {
            ago(Duration::from_secs(5))?
        };
        health.revive_by_reply(&leg(&[dead]), reply_minted_at);
        assert_eq!(fresh, !health.is_known_dead(&dead));
        let reached = registry.write_off(stock, &|_, _| Cover::Unknown);
        if fresh {
            assert_eq!(Vec::<HoprPseudonym>::new(), reached, "revived: no session is reached");
            assert!(registry.pending.contains_key(&surb_id(1)) && registry.pending.contains_key(&surb_id(2)));
            assert!(registry.invalid().is_empty(), "and nothing is written off");
            assert!(!registry.bumped.contains_key(&(stocked, dead)));
        } else {
            assert_eq!(
                vec![stocked],
                reached,
                "still dead: the stock reaches its session, the probe none"
            );
            assert!(!registry.pending.contains_key(&surb_id(1)));
        }
        Ok(())
    }

    /// A reply that revives a relayer takes its verdict and its death out one after the other, so the
    /// write-off can find the verdict still standing and the death already gone: the revival, caught half
    /// way. It cancels the write-off as a finished revival does. Taken for no death at all instead, it would
    /// make a probe through the relayer stock and wipe the whole generation of a Session the dead relayer
    /// never reached.
    #[rstest::rstest]
    #[case::confirmed_dead(false)]
    #[case::on_probation(true)]
    fn a_relayer_caught_half_way_through_its_revival_should_reach_no_session(#[case] on_probation: bool) {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let unreached = HoprPseudonym::random();
        let dead = key();
        judge_dead(&health, dead);
        if on_probation {
            // The verdict lapsed, as `refresh` lapses a confirmed one.
            health.dead.remove(&dead);
            health.dead_since.remove(&dead);
            health.confirmed.remove(&dead);
            health.probation.insert(dead);
        }
        // A probe: minted through the relayer after it was judged dead.
        registry.pending.insert(
            surb_id(1),
            PendingSurb {
                exit_tag: 0,
                pseudonym: unreached,
                ..pending_to(&[dead], None, 0)
            },
        );
        let stock = registry.dead_stock();
        assert_eq!(1, stock.len(), "found while the relayer is dead");

        // Where the write-off may see a reply's revival: the death is gone, the verdict not yet.
        health.known_dead_since.remove(&dead);
        assert!(health.is_confirmed_dead(&dead));
        assert_eq!(
            Vec::<HoprPseudonym>::new(),
            registry.write_off(stock, &|_, _| Cover::Unknown),
            "no session is reached"
        );
        assert!(registry.pending.contains_key(&surb_id(1)), "the probe stays pending");
        assert!(registry.invalid().is_empty(), "and nothing is written off");
        assert!(!registry.bumped.contains_key(&(unreached, dead)));
    }

    /// A SURB whose reply came home between the walk and the write-off is settled, not written off: the
    /// counterparty no longer holds it.
    #[test]
    fn a_surb_spent_during_the_walk_should_not_be_written_off() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        judge_dead(&registry.relayer_health, dead);
        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));

        let stock = registry.dead_stock();
        registry.pending.remove(&surb_id(1));
        assert!(registry.write_off(stock, &|_, _| Cover::Unknown).is_empty());
        assert!(registry.invalid().is_empty(), "it is not counted as held");
        assert!(!registry.written_off_legs.contains_key(&surb_id(1)), "nor remembered");
    }

    /// The flush gates its walks on these, so a quiet node walks nothing.
    #[test]
    fn the_walks_should_be_gated_on_a_relayer_being_known_dead_and_a_write_off_standing() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        assert!(!health.any_known_dead() && !registry.has_write_offs());
        assert!(registry.dead_stock().is_empty());

        registry.pending.insert(surb_id(1), pending_to(&[dead], None, 0));
        // Bumped for already, so that the write-off stays counted instead of going with a wipe.
        registry.bumped.insert((*SESSION, dead), Instant::now());
        judge_dead(&health, dead);
        assert!(health.any_known_dead());
        registry.write_off_dead();
        assert!(registry.has_write_offs());

        health.dead.remove(&dead);
        assert!(!health.any_known_dead());
        health.probation.insert(dead);
        assert!(health.any_known_dead(), "probation is known dead");
    }

    /// The page size of the Linux targets this runs on, which `/proc/self/statm` counts in.
    #[cfg(target_os = "linux")]
    const PAGE_BYTES: usize = 4096;

    /// Resident memory of this process, in bytes.
    #[cfg(target_os = "linux")]
    fn resident_bytes() -> anyhow::Result<usize> {
        let statm = std::fs::read_to_string("/proc/self/statm").context("reading /proc/self/statm")?;
        let pages: usize = statm
            .split_whitespace()
            .nth(1)
            .context("no resident figure")?
            .parse()
            .context("resident pages")?;
        Ok(pages * PAGE_BYTES)
    }

    /// Fills a map of a million records, then churns it through eviction and removal as a node under load
    /// would, and checks that `record_bytes` does not understate what the process really holds.
    ///
    /// Reads the resident set, so it needs a process to itself: `cargo nextest run --run-ignored only`.
    #[cfg(target_os = "linux")]
    fn assert_budget_covers_resident_memory<V: Copy>(value: V) -> anyhow::Result<()> {
        use crate::protocol::surb_map::record_bytes;

        const RECORDS: u64 = 1_000_000;
        /// The accounted figure may fall short of the measurement by this factor at most.
        const SLACK: f64 = 1.10;
        let id = |n: u64| n.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes();

        let before = resident_bytes()?;
        let map = RandomEvictionMap::<V>::with_seed(RECORDS as usize, SEED);
        for n in 0..RECORDS {
            map.insert(id(n), value);
        }
        for n in RECORDS..4 * RECORDS {
            map.insert(id(n), value);
        }
        for n in (RECORDS..3 * RECORDS).step_by(3) {
            map.remove(&id(n));
        }
        for n in 10 * RECORDS..11 * RECORDS {
            map.insert(id(n), value);
        }
        let per_record = (resident_bytes()? - before) as f64 / map.len() as f64;
        let accounted = record_bytes::<V>() as f64;
        eprintln!("{} B per record resident, {accounted} accounted", per_record.round());
        assert!(
            accounted * SLACK >= per_record,
            "a record costs {per_record:.0} B, more than the {accounted} B accounted"
        );
        Ok(())
    }

    // -- covered write-offs: the counterparty has named the dead relayer, so the generation is kept

    /// What the counterparty says: it has set exactly these relayers aside, each since the instant given, for every
    /// session.
    fn names(entries: Vec<(OffchainPublicKey, Instant)>) -> impl Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover {
        move |_, relayer| {
            entries
                .iter()
                .find(|(named, _)| named == relayer)
                .map_or(Cover::Unknown, |(_, onset)| Cover::Named {
                    first: *onset,
                    last: *onset,
                })
        }
    }

    /// An onset late enough that every SURB minted so far was minted well before it (and so was purged).
    fn onset_after_the_stock() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    /// One flush's write-off of the standing verdicts, with the counterparty saying what `covered` says.
    fn write_off_with_cover(
        registry: &SurbRoundTripRegistry,
        covered: impl Fn(&HoprPseudonym, &OffchainPublicKey) -> Cover,
    ) -> Vec<HoprPseudonym> {
        registry.age_write_offs();
        registry.write_off_dead_stock(&covered)
    }

    fn pending_through(relayers: &[OffchainPublicKey]) -> PendingSurb {
        pending_to(relayers, None, 0)
    }

    /// A black hole whose SURBs are all first and named: no session reached, the SURBs leave `pending` uncounted, the
    /// pair is handled once, no probe wiped.
    #[test]
    fn a_named_black_hole_with_the_relayer_first_everywhere_keeps_the_generation() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let [dead, alive] = [(); 2].map(|_| key());
        for seed in 1..=3 {
            registry.pending.insert(surb_id(seed), pending_through(&[dead]));
        }
        registry.pending.insert(surb_id(4), pending_through(&[alive]));
        registry.pending.insert(surb_id(5), pending_through(&[alive, key()]));
        judge_dead(&health, dead);
        health.probed.insert(alive, 1);
        health.probe_wait.insert(alive, Instant::now());
        let covered = names(vec![(dead, onset_after_the_stock())]);

        assert!(
            write_off_with_cover(&registry, &covered).is_empty(),
            "the session is not reached"
        );
        for seed in 1..=3 {
            assert!(
                registry.pending.get(&surb_id(seed)).is_none(),
                "the relayer's SURB leaves pending"
            );
            assert!(
                registry.written_off_legs.contains_key(&surb_id(seed)),
                "its leg is kept for a late reply"
            );
        }
        assert!(
            registry.pending.contains_key(&surb_id(4)) && registry.pending.contains_key(&surb_id(5)),
            "the healthy rest of the stock is untouched"
        );
        assert!(
            registry.written_off.is_empty(),
            "nothing is added to the written-off count"
        );
        assert!(registry.invalid().is_empty());
        assert!(
            registry.bumped.contains_key(&(*SESSION, dead)) && registry.covered_pairs.contains_key(&(*SESSION, dead))
        );
        assert!(
            health.probed.contains_key(&alive) && health.probe_wait.contains_key(&alive),
            "no probe is wiped"
        );
        assert_eq!(1, registry.take_covered_write_offs());

        registry.pending.insert(surb_id(6), pending_through(&[dead]));
        assert!(
            write_off_with_cover(&registry, &covered).is_empty(),
            "the pair is not reported again"
        );
        assert_eq!(0, registry.take_covered_write_offs());
    }

    /// The Exit named A, the Entry judges B (never purged): B's session is bumped as before; A is covered.
    #[test]
    fn a_relayer_the_counterparty_did_not_name_is_bumped_for() {
        let registry = SurbRoundTripRegistry::default();
        let [named, other] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[other]));
        judge_dead(&registry.relayer_health(), other);
        let covered = names(vec![(named, onset_after_the_stock())]);

        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, &covered),
            "B is not covered by naming A"
        );
        assert!(registry.covered_pairs.is_empty());
        assert_eq!(0, registry.take_covered_write_offs());

        // Both dead in one pass, only one named: the session is bumped, nothing is covered.
        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_through(&[named]));
        registry.pending.insert(surb_id(2), pending_through(&[other]));
        judge_dead(&registry.relayer_health(), named);
        judge_dead(&registry.relayer_health(), other);
        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, &covered));
        assert!(registry.covered_pairs.is_empty());
    }

    /// The counterparty purges SURBs with the relayer first. With a two-hop return path, one with the relayer first is
    /// covered; any stock with it deeper makes the session a bump, whatever hop the verdict is about.
    #[test]
    fn only_a_relayer_first_on_every_stock_surb_is_covered() {
        let [dead, alive] = [(); 2].map(|_| key());
        let covered = names(vec![(dead, onset_after_the_stock())]);

        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_through(&[dead, alive]));
        registry.pending.insert(surb_id(2), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);
        assert!(
            write_off_with_cover(&registry, &covered).is_empty(),
            "first on both legs: covered"
        );
        assert!(registry.pending.is_empty());

        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        registry.pending.insert(surb_id(2), pending_through(&[alive, dead]));
        judge_dead(&registry.relayer_health(), dead);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, &covered),
            "deeper on one leg: a bump"
        );
        assert!(registry.covered_pairs.is_empty());

        let registry = SurbRoundTripRegistry::default();
        registry.pending.insert(surb_id(1), pending_through(&[alive, dead]));
        judge_dead(&registry.relayer_health(), dead);
        registry.relayer_health().dead_over.insert(dead, Hop::FromRelayer);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, &covered),
            "a verdict about the hop from another relayer does not change that"
        );
    }

    /// Not named: identical to a verdict without the cover.
    #[test]
    fn an_unnamed_verdict_bumps_as_before() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, alive] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        registry.pending.insert(surb_id(2), pending_through(&[alive]));
        judge_dead(&registry.relayer_health(), dead);

        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, |_, _| Cover::Unknown));
        assert!(registry.pending.is_empty(), "the wipe takes the whole stock");
        assert!(registry.invalid().is_empty());
        assert!(registry.covered_pairs.is_empty());
        assert_eq!(0, registry.take_covered_write_offs());
    }

    /// The cover is decided per session: another session of the same relayer without it is bumped.
    #[test]
    fn the_cover_is_decided_per_session() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        let other = HoprPseudonym::random();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        registry.pending.insert(
            surb_id(2),
            PendingSurb {
                pseudonym: other,
                ..pending_through(&[dead])
            },
        );
        judge_dead(&registry.relayer_health(), dead);

        let covered_session = *SESSION;
        let onset = onset_after_the_stock();
        let reached = write_off_with_cover(&registry, move |pseudonym, _| {
            if *pseudonym == covered_session {
                Cover::Named {
                    first: onset,
                    last: onset,
                }
            } else {
                Cover::Unknown
            }
        });
        assert_eq!(vec![other], reached);
        assert!(registry.covered_pairs.contains_key(&(*SESSION, dead)));
    }

    /// The switch off: the predicate the flush passes says nothing is covered, whatever the counterparty says.
    #[test]
    fn the_switch_off_leaves_every_verdict_to_bump() {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);

        let onset = onset_after_the_stock();
        let off = cover_predicate(false, move |_, _| Cover::Named {
            first: onset,
            last: onset,
        });
        let on = cover_predicate(true, move |_, _| Cover::Named {
            first: onset,
            last: onset,
        });
        assert!(
            on(&SESSION, &dead)
                == Cover::Named {
                    first: onset,
                    last: onset
                }
                && off(&SESSION, &dead) == Cover::Unknown
        );
        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, off));
    }

    /// Covered SURBs minted well before the onset are not counted; those within a mixing delay of it or after are, and
    /// are no reason to bump.
    #[test]
    fn the_covered_surbs_are_counted_only_from_a_mixing_delay_before_the_onset() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        let onset = Instant::now();
        for (seed, minted_ago) in [(1, 30), (2, 3), (3, 1)] {
            registry.pending.insert(
                surb_id(seed),
                PendingSurb {
                    minted_at: ago(Duration::from_secs(minted_ago))?,
                    ..pending_through(&[dead])
                },
            );
        }
        // After the verdict the onset is in the past: the verdict is now, the Exit set the relayer aside before it.
        judge_dead(&health, dead);

        assert!(write_off_with_cover(&registry, names(vec![(dead, onset)])).is_empty());
        assert!(registry.pending.is_empty(), "all three leave pending");
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "only the SURB minted 1 s before the onset is counted: the 30 s and 3 s old ones were purged"
        );
        Ok(())
    }

    /// A SURB minted through the relayer after the verdict is a probe: written off and counted as ever, reports
    /// nothing.
    #[test]
    fn a_probe_after_a_covered_verdict_is_written_off_as_before() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(
            surb_id(1),
            PendingSurb {
                minted_at: ago(Duration::from_secs(5))?,
                ..pending_through(&[dead])
            },
        );
        judge_dead(&health, dead);
        health.known_dead_since.insert(dead, ago(Duration::from_secs(2))?);
        let covered = names(vec![(dead, onset_after_the_stock())]);
        assert!(write_off_with_cover(&registry, &covered).is_empty());
        assert!(registry.invalid().is_empty());

        registry.pending.insert(surb_id(2), pending_through(&[dead]));
        assert!(write_off_with_cover(&registry, &covered).is_empty());
        assert!(registry.pending.get(&surb_id(2)).is_none());
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "the probe is counted, as through any relayer already handled"
        );
        Ok(())
    }

    /// The confirmation is read once more right before the pair is marked: a relayer revived while the predicate was
    /// being asked is not marked handled.
    #[test]
    fn a_relayer_revived_while_the_cover_is_asked_is_not_marked() {
        let registry = SurbRoundTripRegistry::default();
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&health, dead);
        let onset = onset_after_the_stock();
        let reviving = {
            let health = health.clone();
            move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
                health.dead.remove(relayer);
                health.confirmed.remove(relayer);
                Cover::Named {
                    first: onset,
                    last: onset,
                }
            }
        };

        assert!(write_off_with_cover(&registry, reviving).is_empty());
        assert!(
            registry.bumped.is_empty() && registry.covered_pairs.is_empty(),
            "nothing is marked"
        );
        assert_eq!(0, registry.take_covered_write_offs());
        assert!(registry.pending.contains_key(&surb_id(1)), "and nothing is written off");
    }

    /// After a covered write-off the relayer is revived and dies again: inside the cooldown with nothing named it is
    /// written off, not reported, not covered; outside it, a new verdict, covered again.
    #[test]
    fn a_covered_pair_revived_and_judged_again_follows_the_cooldown() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let registry = &recorder.registry;
        let health = registry.relayer_health();
        let dead = key();
        let covered = |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
            if *relayer == dead {
                Cover::Named {
                    first: onset_after_the_stock(),
                    last: onset_after_the_stock(),
                }
            } else {
                Cover::Unknown
            }
        };
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&health, dead);
        assert!(write_off_with_cover(registry, covered).is_empty());
        assert!(registry.covered_pairs.contains_key(&(*SESSION, dead)));

        registry.pending.insert(surb_id(2), pending_through(&[dead]));
        recorder.on_replied(&surb_id(2));
        assert!(!health.is_known_dead(&dead), "revived by a reply");
        registry.age_write_offs();
        assert!(registry.covered_pairs.is_empty(), "a cover does not outlive the death");
        assert_eq!(1, registry.bumped.len(), "the mark is kept for the cooldown");

        registry.pending.insert(surb_id(3), pending_through(&[dead]));
        judge_dead(&health, dead);
        assert!(
            write_off_with_cover(registry, |_, _| Cover::Unknown).is_empty(),
            "inside the cooldown: nothing reported"
        );
        assert!(registry.covered_pairs.is_empty(), "and not a cover either");
        assert_eq!(
            HashMap::from([(*SESSION, (1, 1.0))]),
            registry.invalid(),
            "written off as before"
        );

        health.dead.remove(&dead);
        health.known_dead_since.remove(&dead);
        for mut entry in registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        registry.age_write_offs();
        assert!(registry.bumped.is_empty());

        registry.pending.insert(surb_id(4), pending_through(&[dead]));
        judge_dead(&health, dead);
        assert!(
            write_off_with_cover(registry, covered).is_empty(),
            "a new verdict, covered again"
        );
        assert!(registry.covered_pairs.contains_key(&(*SESSION, dead)));
        Ok(())
    }

    // -- the cover is a lease

    /// A pair covered at `t0` by a notice: `through` SURBs through `dead` (first, minted well before the onset),
    /// `others` through `alive`; a pass runs `at(secs, says)` after it.
    struct Lease {
        recorder: SurbTelemetryCodec<()>,
        dead: OffchainPublicKey,
        t0: Instant,
    }

    impl Lease {
        fn new(through: u8, others: u8) -> anyhow::Result<Self> {
            let (graph, _me, _peers) = graph_with(0);
            let recorder = recorder(graph);
            let [dead, alive] = [(); 2].map(|_| key());
            for seed in 1..=through {
                recorder
                    .registry
                    .pending
                    .insert(surb_id(seed), pending_through(&[dead]));
            }
            for seed in 0..others {
                recorder
                    .registry
                    .pending
                    .insert(surb_id(100 + seed), pending_through(&[alive]));
            }
            judge_dead(&recorder.registry.relayer_health(), dead);
            let t0 = Instant::now();
            let lease = Self { recorder, dead, t0 };
            // Covered by a notice that names the relayer.
            let named = Cover::Named {
                first: onset_after_the_stock(),
                last: onset_after_the_stock(),
            };
            assert!(
                write_off_with_cover(lease.registry(), move |_, _| named).is_empty(),
                "covered by the notice"
            );
            lease.edit(|lease| {
                lease.onset = t0;
                lease.last_named = t0;
            });
            Ok(lease)
        }

        fn registry(&self) -> &SurbRoundTripRegistry {
            &self.recorder.registry
        }

        fn edit(&self, change: impl FnOnce(&mut CoverLease)) {
            let mut lease = self
                .registry()
                .covered_pairs
                .get_mut(&(*SESSION, self.dead))
                .expect("a covered pair");
            change(&mut lease);
        }

        fn read<T>(&self, read: impl FnOnce(&CoverLease) -> T) -> T {
            read(
                &self
                    .registry()
                    .covered_pairs
                    .get(&(*SESSION, self.dead))
                    .expect("a covered pair"),
            )
        }

        /// The instant `secs` seconds after the cover.
        fn at(&self, secs: u64) -> Instant {
            self.t0 + Duration::from_secs(secs)
        }

        /// What the counterparty says: named since `first` seconds after the cover, the last notice `last` seconds
        /// after it.
        fn named(&self, first: u64, last: u64) -> Cover {
            Cover::Named {
                first: self.at(first),
                last: self.at(last),
            }
        }

        /// A pass `secs` after the cover that finds the relayer named since `first`, with its last notice at the pass.
        fn pass_named(&self, secs: u64, first: u64) -> Vec<HoprPseudonym> {
            self.pass(secs, self.named(first, secs))
        }

        /// What the counterparty says: its notices ended, the streak's last `last` seconds after the cover and its
        /// first at the cover.
        fn ended(&self, last: u64) -> Cover {
            self.ended_from(0, last)
        }

        /// As `ended`, for the streak that began `first` seconds after the cover.
        fn ended_from(&self, first: u64, last: u64) -> Cover {
            Cover::Ended {
                first: self.at(first),
                last: self.at(last),
            }
        }

        /// One pass of the lease check `secs` after the cover with what the counterparty says then.
        fn pass(&self, secs: u64, says: Cover) -> Vec<HoprPseudonym> {
            self.registry().check_leases(&move |_, _| says, self.at(secs))
        }

        /// The session's other SURBs have had `n` replies since the cover (counted as the reply path counts them).
        fn others_replied(&self, n: u64) {
            self.edit(|lease| lease.others = n);
        }

        /// A reply comes home on covered SURB `seed`: through the relayer.
        fn reply_through(&self, seed: u8) {
            self.recorder.on_replied(&surb_id(seed));
        }

        fn dead_still(&self) -> bool {
            self.registry().relayer_health().is_known_dead(&self.dead)
        }

        fn settled(&self) -> bool {
            self.read(|lease| lease.settled)
        }
    }

    /// Notices every 2 s to 44 s, two lost a little before the cover is final (8 and 10 s), plenty of other replies and
    /// none through the relayer: never withdrawn, final at `LEASE_FINAL_AFTER`.
    #[test]
    fn two_lost_notices_in_a_window_never_withdraw_a_cover_that_became_final() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        // On the grid of the notices, a little before the cover is final.
        let lost = (LEASE_FINAL_AFTER.as_secs() - 8) & !1;
        let notices: Vec<u64> = (0..=44).step_by(2).filter(|n| *n != lost && *n != lost + 2).collect();
        // What the Entry's record says at `ms`: named while the last notice is at most 5 s old.
        let says = |ms: u64| -> Cover {
            let last = notices.iter().copied().filter(|n| n * 1000 <= ms).max().unwrap_or(0);
            if ms - last * 1000 <= 5000 {
                let first = notices
                    .iter()
                    .copied()
                    .rev()
                    .take_while(|n| *n <= last)
                    .fold(last, |first, n| if first - n <= 5 { n } else { first });
                lease.named(first, last)
            } else {
                lease.ended(last)
            }
        };
        // Passes every half second, so that the 6 s gap is seen as ended before the next notice arrives.
        let mut saw_ended = false;
        for half in 0..=120 {
            let ms = half * 500;
            let t = ms / 1000;
            lease.others_replied(28 + t * 3);
            let says = says(ms);
            saw_ended |= matches!(says, Cover::Ended { last, .. } if last == lease.at(lost - 2));
            let withdrawn = lease
                .registry()
                .check_leases(&move |_, _| says, lease.t0 + Duration::from_millis(ms));
            assert!(withdrawn.is_empty(), "never withdrawn, at {ms} ms");
        }
        assert!(saw_ended, "the gap after the lost notices is seen as an end");
        assert!(lease.settled(), "and final");
        assert_eq!(0, lease.registry().take_covered_withdrawals());
        Ok(())
    }

    /// "Named" is the last notice, not the pass: a take-back late in the hold is still seen named at
    /// `LEASE_FINAL_AFTER`, which is no proof of a give-up; not final, the evidence decides once the streak ended.
    #[test]
    fn a_relayer_still_read_as_named_after_its_last_notice_is_not_final_at_the_caps_pass() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        let cap = LEASE_FINAL_AFTER.as_secs();
        lease.others_replied(10);
        // Notices every 2 s up to `cap - 5`, then none (the Exit took the relayer back).
        let last = cap - 5;
        for t in (2..=last).step_by(2) {
            assert!(lease.pass(t, lease.named(0, t)).is_empty());
        }
        assert!(
            lease.pass(cap, lease.named(0, last)).is_empty(),
            "named by the record at the cap"
        );
        assert!(!lease.settled(), "but its last notice was before the cap: not final");
        lease.others_replied(1_000);
        assert_eq!(
            vec![*SESSION],
            lease.pass(last + 9, lease.ended(last)),
            "the evidence decides: withdrawn after the absence delay"
        );
        Ok(())
    }

    /// The mirror: the last notice at or after `LEASE_FINAL_AFTER` after the onset is final, seen named.
    #[test]
    fn a_relayer_whose_last_notice_is_at_the_cap_is_final() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        let cap = LEASE_FINAL_AFTER.as_secs();
        lease.others_replied(10);
        assert!(lease.pass(cap - 1, lease.named(0, cap - 2)).is_empty());
        assert!(!lease.settled());
        assert!(lease.pass(cap, lease.named(0, cap)).is_empty());
        assert!(lease.settled(), "named at the cap: final");
        lease.others_replied(1_000);
        assert!(lease.pass(cap + 20, lease.ended(cap)).is_empty(), "and never withdrawn");
        Ok(())
    }

    /// A take-back at the end of the hold has its last notice about `HOLD_MAX` after the onset: not final until one
    /// notice spacing later; a last notice a spacing after the cap is final.
    #[test]
    fn a_take_back_at_the_holds_cap_is_not_final_and_one_spacing_later_is() -> anyhow::Result<()> {
        let cap = HOLD_MAX.as_secs();
        let spacing = SET_ASIDE_NOTICE_SPACING.as_secs();
        let lease = Lease::new(4, 28)?;
        lease.others_replied(10);
        for t in (2..cap).step_by(2) {
            assert!(lease.pass_named(t, 0).is_empty());
        }
        assert!(lease.pass(cap, lease.named(0, cap)).is_empty(), "a notice at the cap");
        assert!(!lease.settled(), "named at the cap only: not final");
        lease.others_replied(1_000);
        assert_eq!(
            vec![*SESSION],
            lease.pass(cap + 9, lease.ended(cap)),
            "taken back: decided on the evidence"
        );

        let lease = Lease::new(4, 28)?;
        lease.others_replied(10);
        assert!(lease.pass(cap + spacing, lease.named(0, cap + spacing)).is_empty());
        assert!(lease.settled(), "named a spacing after the cap: final");
        Ok(())
    }

    /// Two notices lost in a row inside the first 10 s: nothing is decided, the streak that follows is the same
    /// set-aside, and the cover goes on until it is final.
    #[test]
    fn two_lost_notices_early_decide_nothing() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        lease.others_replied(100);
        // Notices at 0, 2, 4 (the ones at 6 and 8 lost), then every 2 s from 10: the record is named through 9 s.
        for t in 0..=9 {
            assert!(lease.pass_named(t, 0).is_empty(), "at {t} s");
        }
        assert!(
            lease.pass(10, lease.ended(4)).is_empty(),
            "six seconds without a notice are not nine"
        );
        assert!(lease.pass_named(11, 10).is_empty(), "the notices resume");
        assert_eq!(
            lease.at(0),
            lease.read(|l| l.onset),
            "the same set-aside: the onset stays"
        );
        for t in 11..=40 {
            assert!(lease.pass_named(t, 10).is_empty());
        }
        assert!(lease.settled(), "final at the onset plus the hold's cap");
        Ok(())
    }

    /// A streak that starts 6 s late and runs to the end of its window: final.
    #[test]
    fn a_late_streak_that_runs_to_the_end_of_the_window_is_final() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        lease.edit(|l| l.onset = lease.at(6));
        lease.others_replied(100);
        for t in (6..=60).step_by(2) {
            let says = if t <= 49 { lease.named(6, t) } else { lease.ended(50) };
            assert!(lease.pass(t, says).is_empty(), "at {t} s");
        }
        assert!(lease.settled());
        Ok(())
    }

    /// Named until the lease's onset plus `LEASE_FINAL_AFTER`, then silence for good: final, however long it lasts and
    /// however much comes home on other SURBs.
    #[test]
    fn a_relayer_named_until_the_holds_cap_and_then_silence_is_final() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        lease.others_replied(1_000);
        // Sparse passes: the one that sees it ended finds its last notice at the cap.
        assert!(lease.pass_named(5, 0).is_empty());
        let cap = LEASE_FINAL_AFTER.as_secs();
        assert!(lease.pass(cap + 13, lease.ended(cap)).is_empty());
        assert!(
            lease.settled(),
            "named the cap after the onset: given up by the Exit, not taken back"
        );
        assert!(lease.pass(300, lease.ended(cap)).is_empty());
        assert_eq!(0, lease.registry().take_covered_withdrawals());

        // Just short of the cap it is an early end, decided as usual.
        let lease = Lease::new(4, 28)?;
        lease.others_replied(1_000);
        assert!(lease.pass_named(LEASE_FINAL_AFTER.as_secs() - 1, 0).is_empty());
        lease.others_replied(2_000);
        assert_eq!(
            vec![*SESSION],
            lease.pass(200, lease.ended(LEASE_FINAL_AFTER.as_secs() - 1)),
            "a second short of the cap: taken back"
        );
        Ok(())
    }

    /// The notices stop 6 s after the onset and a reply comes home through the relayer: settled at once, without the
    /// 9 s wait. The relayer's verdict stands.
    #[test]
    fn a_reply_through_the_relayer_settles_at_once_without_waiting_for_the_absence_delay() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        assert!(lease.pass_named(5, 0).is_empty());
        lease.edit(|l| l.last_home = Some(lease.at(7)));
        assert!(
            lease.pass(8, lease.ended(6)).is_empty(),
            "two seconds after the last notice"
        );
        assert!(lease.settled(), "settled by the reply through it");
        assert!(lease.dead_still(), "its verdict stands until its probe");
        lease.others_replied(1_000);
        assert!(lease.pass(100, lease.ended(6)).is_empty(), "never bumped afterwards");
        Ok(())
    }

    /// A reply through the relayer that came home BEFORE the last notice does not settle the pair.
    #[test]
    fn a_reply_through_the_relayer_before_the_last_notice_does_not_settle_the_pair() -> anyhow::Result<()> {
        let lease = Lease::new(4, 28)?;
        lease.edit(|l| l.last_home = Some(lease.at(3)));
        lease.others_replied(100);
        assert!(lease.pass_named(6, 0).is_empty());
        lease.others_replied(200);
        assert_eq!(
            vec![*SESSION],
            lease.pass(20, lease.ended(6)),
            "the reply was before the last notice: the cover is withdrawn"
        );
        Ok(())
    }

    /// The notices stop 6 s after the onset and nothing comes home through the relayer while other replies do:
    /// withdrawn at the first pass at or after the last notice plus 9 s, once, and not before.
    #[test]
    fn replies_on_other_surbs_without_one_through_the_relayer_withdraw_the_cover_once_after_the_delay()
    -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(6, 0).is_empty());
        lease.others_replied(12);
        assert!(
            lease.pass(14, lease.ended(6)).is_empty(),
            "eight seconds after the last notice: not yet"
        );
        assert!(lease.registry().covered_pairs.contains_key(&(*SESSION, lease.dead)));
        assert_eq!(
            vec![*SESSION],
            lease.pass(15, lease.ended(6)),
            "nine seconds: withdrawn"
        );
        assert!(!lease.registry().covered_pairs.contains_key(&(*SESSION, lease.dead)));
        assert_eq!(1, lease.registry().take_covered_withdrawals());
        assert!(lease.pass(16, lease.ended(6)).is_empty(), "and not again");
        assert_eq!(0, lease.registry().take_covered_withdrawals());
        Ok(())
    }

    /// A relayer revived while its lease is checked (a probe's reply lands after the pairs were collected) is not
    /// withdrawn: its death ended, and the lease goes with it, with no advance.
    #[test]
    fn a_relayer_revived_while_its_lease_is_checked_is_not_withdrawn() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(6, 0).is_empty());
        lease.others_replied(12);
        let health = lease.registry().relayer_health();
        let (first, last) = (lease.at(0), lease.at(6));
        let reviving = move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
            health.dead.remove(relayer);
            health.confirmed.remove(relayer);
            health.known_dead_since.remove(relayer);
            Cover::Ended { first, last }
        };
        assert!(lease.registry().check_leases(&reviving, lease.at(15)).is_empty());
        assert_eq!(0, lease.registry().take_covered_withdrawals());
        lease.registry().age_write_offs();
        assert!(
            lease.registry().covered_pairs.is_empty(),
            "the lease went with the death"
        );
        Ok(())
    }

    /// Replies on other SURBs while the relayer is still named do not count towards a withdrawal: the snapshot at the
    /// last pass that found it named leaves them out.
    #[test]
    fn replies_while_the_relayer_is_named_do_not_count_after_the_streak_ends() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        lease.others_replied(12);
        assert!(lease.pass_named(5, 0).is_empty(), "named: the twelve are snapshotted");
        assert!(
            lease.pass(20, lease.ended(6)).is_empty(),
            "ended: none came home since, nothing to withdraw on"
        );
        assert!(lease.registry().covered_pairs.contains_key(&(*SESSION, lease.dead)));
        lease.others_replied(24);
        assert_eq!(
            vec![*SESSION],
            lease.pass(21, lease.ended(6)),
            "twelve more after the end: withdrawn"
        );
        Ok(())
    }

    /// A new streak whose first notice comes 9 s or more after the last one the lease saw is a new set-aside, though
    /// no pass saw the notices absent: the onset moves, and the lease is not final at once.
    #[test]
    fn a_new_streak_after_a_gap_no_pass_saw_is_a_new_set_aside() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass(8, lease.named(0, 8)).is_empty());
        assert!(
            lease.pass(16, lease.ended(8)).is_empty(),
            "eight seconds: nothing decided"
        );
        assert!(lease.pass(19, lease.named(19, 19)).is_empty());
        assert!(!lease.settled(), "a new set-aside, not the old streak's cap");
        assert_eq!(lease.at(19), lease.read(|l| l.onset));
        assert!(lease.pass(21, lease.named(19, 21)).is_empty());
        lease.others_replied(100);
        assert_eq!(
            vec![*SESSION],
            lease.pass(30, lease.ended_from(19, 21)),
            "taken back in the new streak: withdrawn"
        );
        Ok(())
    }

    /// A new streak that the lease first reads as ended (no pass saw it named) is a new set-aside, as one read as
    /// named is: the onset moves and the lease is not final across the gap.
    #[test]
    fn a_new_streak_first_read_as_ended_is_a_new_set_aside() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass(8, lease.named(0, 8)).is_empty());
        assert!(
            lease.pass(16, lease.ended(8)).is_empty(),
            "eight seconds: nothing decided"
        );
        assert!(lease.pass(25, lease.ended_from(19, 19)).is_empty());
        assert!(!lease.settled(), "a new set-aside, not the old streak's cap");
        assert_eq!(lease.at(19), lease.read(|l| l.onset));
        lease.others_replied(100);
        assert_eq!(
            vec![*SESSION],
            lease.pass(29, lease.ended_from(19, 19)),
            "taken back in the new streak: withdrawn"
        );
        Ok(())
    }

    /// Replies from before a notice that the lease first reads as ended do not count towards a withdrawal.
    #[test]
    fn replies_before_a_notice_first_read_as_ended_do_not_count() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(5, 0).is_empty());
        lease.others_replied(12);
        assert!(lease.pass(15, lease.ended(8)).is_empty());
        assert!(
            lease.pass(17, lease.ended(8)).is_empty(),
            "nine seconds, but no reply since the notice"
        );
        assert!(lease.registry().covered_pairs.contains_key(&(*SESSION, lease.dead)));
        lease.others_replied(24);
        assert_eq!(
            vec![*SESSION],
            lease.pass(18, lease.ended(8)),
            "twelve more after it: withdrawn"
        );
        Ok(())
    }

    /// The replies that come home while the last notice still reads named are the relayer's head start: they do not
    /// count towards a withdrawal.
    #[test]
    fn replies_while_the_last_notice_still_reads_named_are_the_relayers_head_start() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass(5, lease.named(0, 5)).is_empty());
        lease.others_replied(12);
        assert!(lease.pass(7, lease.named(0, 5)).is_empty());
        assert!(lease.pass(15, lease.ended(5)).is_empty(), "not withdrawn");
        assert!(lease.registry().covered_pairs.contains_key(&(*SESSION, lease.dead)));
        Ok(())
    }

    /// A quiet session: no bump, undecided; a streak named again after the absence is a new set-aside; given up without
    /// a bump after `WRITE_OFF_HORIZON`.
    #[test]
    fn a_quiet_session_is_waited_for_a_new_streak_is_a_new_set_aside_and_the_lease_is_given_up_after_the_horizon()
    -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(5, 0).is_empty());
        assert!(
            lease.pass(20, lease.ended(6)).is_empty(),
            "nothing came home: undecided"
        );
        assert!(
            lease.read(|l| l.absent),
            "the lease saw the notices absent beyond the delay"
        );

        // A new streak, long after: a new set-aside.
        lease.others_replied(50);
        assert!(lease.pass_named(100, 100).is_empty());
        assert_eq!(
            lease.at(100),
            lease.read(|l| l.onset),
            "the onset moved to the new streak"
        );
        assert!(!lease.read(|l| l.absent));
        // The new streak ends early: decided as usual, on what came home since the snapshot.
        assert!(lease.pass(120, lease.ended(106)).is_empty(), "nothing came home since");
        lease.others_replied(62);
        assert_eq!(vec![*SESSION], lease.pass(121, lease.ended(106)));

        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(5, 0).is_empty());
        let late = WRITE_OFF_HORIZON.as_secs() + 7;
        assert!(lease.pass(late, lease.ended(6)).is_empty(), "given up: no bump");
        assert!(lease.settled());
        lease.others_replied(1_000);
        assert!(lease.pass(late + 1, lease.ended(6)).is_empty(), "and decided for good");
        Ok(())
    }

    /// The threshold follows the relayer's share of the covered stock, never below eight.
    #[test]
    fn the_replies_that_withdraw_a_cover_follow_the_relayers_share_of_the_stock() -> anyhow::Result<()> {
        // A quarter: eleven do not, twelve do. An eighth: twenty-seven do not, twenty-eight do. A large share: eight.
        for (through, others, needed) in [(4_u8, 12_u8, 12_u64), (4, 28, 28), (12, 8, 8)] {
            let lease = Lease::new(through, others)?;
            assert!(lease.pass_named(6, 0).is_empty());
            lease.others_replied(needed - 1);
            assert!(
                lease.pass(20, lease.ended(6)).is_empty(),
                "{} replies are not enough at {through} of {}",
                needed - 1,
                through + others
            );
            lease.others_replied(needed);
            assert_eq!(vec![*SESSION], lease.pass(21, lease.ended(6)), "{needed} are");
        }
        Ok(())
    }

    /// No record at all: treated as ended, from the last moment the lease saw the relayer named.
    #[test]
    fn a_dropped_record_is_taken_for_an_end_from_the_last_time_the_lease_saw_the_relayer_named() -> anyhow::Result<()> {
        for says in [Cover::Capable, Cover::Unknown] {
            let lease = Lease::new(4, 12)?;
            lease.others_replied(12);
            assert!(
                lease.pass(8, says).is_empty(),
                "{says:?}: eight seconds after the cover is not nine"
            );
            assert_eq!(vec![*SESSION], lease.pass(10, says), "{says:?}: nine seconds and more");
        }
        // Seen named a little before the cover would be final (so no final cover is in play).
        let named_at = LEASE_FINAL_AFTER.as_secs() - 3;
        let lease = Lease::new(4, 12)?;
        assert!(lease.pass_named(named_at, 0).is_empty());
        lease.others_replied(12);
        assert!(
            lease.pass(named_at + 5, Cover::Unknown).is_empty(),
            "the last time it saw the relayer named was at {named_at} s"
        );
        assert_eq!(vec![*SESSION], lease.pass(named_at + 10, Cover::Unknown));

        let lease = Lease::new(4, 12)?;
        lease.edit(|l| l.last_home = Some(lease.at(5)));
        lease.others_replied(12);
        assert!(
            lease.pass(10, Cover::Unknown).is_empty(),
            "a reply through the relayer settles it also then"
        );
        Ok(())
    }

    /// A relayer that is not dead any more has nothing to withdraw, and the session going away drops the lease.
    #[test]
    fn a_revived_relayer_or_a_forgotten_session_ends_the_lease_without_a_bump() -> anyhow::Result<()> {
        let lease = Lease::new(4, 12)?;
        lease.others_replied(12);
        let health = lease.registry().relayer_health();
        health.dead.remove(&lease.dead);
        health.confirmed.remove(&lease.dead);
        health.known_dead_since.remove(&lease.dead);
        assert!(lease.pass(60, lease.ended(6)).is_empty());
        lease.registry().age_write_offs();
        assert!(lease.registry().covered_pairs.is_empty() && lease.registry().covered_ids.is_empty());
        assert_eq!(
            0,
            lease.registry().unsettled_leases.load(Ordering::Relaxed),
            "and the reply path is back to one load"
        );

        let lease = Lease::new(4, 12)?;
        lease.registry().forget_session(&SESSION);
        assert!(lease.registry().covered_pairs.is_empty());
        assert_eq!(0, lease.registry().unsettled_leases.load(Ordering::Relaxed));
        Ok(())
    }

    /// A covered SURB's reply is found in `covered_ids` and leaves it; no covered pair means the reply path touches
    /// nothing, and another session's reply touches no lease.
    #[test]
    fn covered_replies_are_attributed_and_cost_nothing_unless_a_lease_is_undecided() -> anyhow::Result<()> {
        let (graph, _me, _peers) = graph_with(0);
        let recorder = recorder(graph);
        let dead = key();
        recorder.registry.pending.insert(surb_id(1), pending_through(&[dead]));
        recorder.on_replied(&surb_id(1));
        assert!(
            recorder.registry.covered_ids.is_empty(),
            "nothing is kept while no pair is covered"
        );

        let lease = Lease::new(4, 0)?;
        assert_eq!(
            4,
            lease.registry().covered_ids.len(),
            "the covered SURBs are attributable"
        );
        assert_eq!(1, lease.registry().unsettled_leases.load(Ordering::Relaxed));
        lease.reply_through(2);
        assert_eq!(3, lease.registry().covered_ids.len(), "a reply consumes its entry");
        assert!(lease.read(|l| l.last_home.is_some()));

        let other = HoprPseudonym::random();
        lease.registry().pending.insert(
            surb_id(200),
            PendingSurb {
                pseudonym: other,
                ..pending_through(&[key()])
            },
        );
        lease.recorder.on_replied(&surb_id(200));
        assert_eq!(
            0,
            lease.read(|l| l.others),
            "the other session's reply counted for nobody"
        );

        assert!(lease.pass_named(5, 0).is_empty());
        lease.edit(|l| l.last_home = Some(lease.at(8)));
        assert!(lease.pass(8, lease.ended(6)).is_empty());
        assert!(lease.settled());
        assert_eq!(
            0,
            lease.registry().unsettled_leases.load(Ordering::Relaxed),
            "the count goes to zero"
        );
        assert!(lease.registry().covered_ids.is_empty());
        let before = lease.read(|l| (l.others, l.last_home));
        lease.reply_through(3);
        assert_eq!(
            before,
            lease.read(|l| (l.others, l.last_home)),
            "a settled lease is not touched"
        );
        Ok(())
    }

    /// A pair that starts waiting pauses its session's production until its wait ends; a notice that covers it
    /// resumes it, and with two waiting pairs only the last one settled does; a bump leaves it to the wipe.
    #[test]
    fn a_waiting_pair_pauses_its_sessions_production_and_a_notice_resumes_it() {
        let registry = registry_waiting(THE_WAIT);
        let [first, second] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[first]));
        registry.pending.insert(surb_id(2), pending_through(&[second]));
        judge_dead(&registry.relayer_health(), first);
        judge_dead(&registry.relayer_health(), second);
        let onset = onset_after_the_stock();
        let says = move |named: Vec<OffchainPublicKey>| {
            move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
                if named.contains(relayer) {
                    Cover::Named {
                        first: onset,
                        last: onset,
                    }
                } else {
                    Cover::Capable
                }
            }
        };

        assert!(write_off_with_cover(&registry, says(vec![])).is_empty());
        let events = registry.take_pause_events();
        assert_eq!(2, events.len(), "one pause per waiting pair: {events:?}");
        assert!(
            events
                .iter()
                .all(|event| matches!(event, PauseEvent::Pause { session, until }
            if *session == *SESSION && *until > Instant::now() && *until <= Instant::now() + THE_WAIT))
        );
        assert!(write_off_with_cover(&registry, says(vec![])).is_empty());
        assert!(
            registry.take_pause_events().is_empty(),
            "a pair that goes on waiting asks nothing more"
        );

        // The first is named: covered; the second still waits, so the session stays paused.
        assert!(write_off_with_cover(&registry, says(vec![first])).is_empty());
        assert!(
            registry.take_pause_events().is_empty(),
            "another pair of the session still waits"
        );
        assert!(write_off_with_cover(&registry, says(vec![first, second])).is_empty());
        assert_eq!(
            vec![PauseEvent::Resume { session: *SESSION }],
            registry.take_pause_events()
        );
    }

    /// Another pair holds the Resume back only while its wait is running; an entry kept past a revival or already run
    /// out is no wait.
    #[test]
    fn only_a_wait_still_running_holds_back_the_resume_of_a_named_pair() -> anyhow::Result<()> {
        enum Other {
            Revived,
            WaitOver,
            StillWaiting,
        }
        for other in [Other::Revived, Other::WaitOver, Other::StillWaiting] {
            let registry = registry_waiting(THE_WAIT);
            let health = registry.relayer_health();
            let [first, second] = [(); 2].map(|_| key());
            registry.pending.insert(surb_id(1), pending_through(&[first]));
            registry.pending.insert(surb_id(2), pending_through(&[second]));
            judge_dead(&health, first);
            judge_dead(&health, second);
            let says = move |named: bool| {
                move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
                    if named && *relayer == first {
                        Cover::Named {
                            first: onset_after_the_stock(),
                            last: onset_after_the_stock(),
                        }
                    } else {
                        Cover::Capable
                    }
                }
            };
            assert!(write_off_with_cover(&registry, says(false)).is_empty());
            assert_eq!(
                2,
                registry.take_pause_events().len(),
                "both wait, the session is paused"
            );
            match other {
                Other::Revived => {
                    health.dead.remove(&second);
                    health.confirmed.remove(&second);
                    health.known_dead_since.remove(&second);
                    assert!(
                        registry.waiting_pairs.contains_key(&(*SESSION, second)),
                        "its entry is kept"
                    );
                }
                Other::WaitOver => {
                    registry.pending.remove(&surb_id(2));
                    registry
                        .waiting_pairs
                        .insert((*SESSION, second), ago(THE_WAIT + Duration::from_secs(1))?);
                }
                Other::StillWaiting => {}
            }
            assert!(write_off_with_cover(&registry, says(true)).is_empty());
            let events = registry.take_pause_events();
            match other {
                Other::StillWaiting => assert!(events.is_empty(), "a wait still running holds the resume back"),
                _ => assert_eq!(vec![PauseEvent::Resume { session: *SESSION }], events),
            }
        }
        Ok(())
    }

    /// A wait that ends in a bump asks for no resume: the wipe clears the pause.
    #[test]
    fn a_wait_that_ends_in_a_bump_leaves_the_pause_to_the_wipe() -> anyhow::Result<()> {
        let registry = registry_waiting(THE_WAIT);
        let dead = key();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);
        let capable = |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Capable;
        assert!(write_off_with_cover(&registry, capable).is_empty());
        assert_eq!(1, registry.take_pause_events().len());
        registry
            .waiting_pairs
            .insert((*SESSION, dead), ago(THE_WAIT + Duration::from_millis(1))?);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, capable),
            "the wait is over: bumped"
        );
        assert!(
            registry.take_pause_events().is_empty(),
            "no resume: the wipe ends the pause"
        );
        Ok(())
    }

    /// Two sessions covered in one pass each get their own share of the stock.
    #[test]
    fn each_session_covered_in_one_pass_gets_its_own_stock_share() {
        let registry = SurbRoundTripRegistry::default();
        let [dead, alive] = [(); 2].map(|_| key());
        let other = HoprPseudonym::random();
        let mut seed = 0;
        for (session, through, others) in [(*SESSION, 4, 6), (other, 2, 8)] {
            for (relayer, count) in [(dead, through), (alive, others)] {
                for _ in 0..count {
                    seed += 1;
                    registry.pending.insert(
                        surb_id(seed),
                        PendingSurb {
                            pseudonym: session,
                            ..pending_through(&[relayer])
                        },
                    );
                }
            }
        }
        judge_dead(&registry.relayer_health(), dead);
        assert!(write_off_with_cover(&registry, names(vec![(dead, onset_after_the_stock())])).is_empty());
        let share = |session: HoprPseudonym| {
            registry
                .covered_pairs
                .get(&(session, dead))
                .map(|lease| (lease.through, lease.stock))
        };
        assert_eq!(Some((4, 10)), share(*SESSION));
        assert_eq!(Some((2, 10)), share(other));
    }

    /// A covered SURB whose record is gone when the write-off moves it leaves no attribution behind with its leg,
    /// whether the cover moves it or counts it.
    #[test]
    fn a_covered_surb_gone_before_the_write_off_leaves_no_attribution() {
        for onset in [onset_after_the_stock(), Instant::now()] {
            let registry = SurbRoundTripRegistry::default();
            let dead = key();
            for seed in 1..=4 {
                registry.pending.insert(surb_id(seed), pending_through(&[dead]));
            }
            judge_dead(&registry.relayer_health(), dead);
            registry.age_write_offs();
            let stock = registry.dead_stock();
            assert_eq!(4, stock.len());
            registry.pending.remove(&surb_id(1));
            let covered = names(vec![(dead, onset)]);
            assert!(registry.write_off(stock, &covered).is_empty());
            assert!(!registry.written_off_legs.contains_key(&surb_id(1)));
            assert!(!registry.covered_ids.contains_key(&surb_id(1)));
            for seed in 2..=4 {
                assert!(registry.written_off_legs.contains_key(&surb_id(seed)));
                assert!(registry.covered_ids.contains_key(&surb_id(seed)));
            }
        }
    }

    /// A covered leg the written-off map evicts takes its attribution with it.
    #[test]
    fn an_evicted_covered_leg_takes_its_attribution_with_it() {
        let registry = SurbRoundTripRegistry::with_records(8, SEED);
        let dead = key();
        for seed in 1..=4 {
            registry.pending.insert(surb_id(seed), pending_through(&[dead]));
        }
        judge_dead(&registry.relayer_health(), dead);
        assert!(write_off_with_cover(&registry, names(vec![(dead, onset_after_the_stock())])).is_empty());
        assert_eq!(4, registry.covered_ids.len());
        for seed in 50..70 {
            registry.remember_written_off(surb_id(seed), leg(&[dead]), Instant::now());
        }
        assert!(
            (1..=4).any(|seed| !registry.written_off_legs.contains_key(&surb_id(seed))),
            "the eviction took a covered leg"
        );
        for entry in registry.covered_ids.iter() {
            assert!(registry.written_off_legs.contains_key(entry.key()));
        }
    }

    /// A relayer deeper behind another dead relayer makes the session advance, whatever the counterparty says of the
    /// one that owns the SURB's write-off.
    #[test]
    fn a_relayer_deeper_behind_another_dead_relayer_bumps_the_session() {
        for b_named in [false, true] {
            let registry = registry_waiting(THE_WAIT);
            let [a, b, alive] = [(); 3].map(|_| key());
            registry.pending.insert(surb_id(1), pending_through(&[a]));
            registry.pending.insert(surb_id(2), pending_through(&[b, a]));
            registry.pending.insert(surb_id(3), pending_through(&[alive]));
            let health = registry.relayer_health();
            judge_dead(&health, a);
            judge_dead(&health, b);
            let onset = onset_after_the_stock();
            let covered = move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
                if *relayer == a || (b_named && *relayer == b) {
                    Cover::Named {
                        first: onset,
                        last: onset,
                    }
                } else {
                    Cover::Capable
                }
            };
            assert_eq!(
                vec![*SESSION],
                write_off_with_cover(&registry, covered),
                "b named: {b_named}"
            );
            assert!(registry.covered_pairs.is_empty(), "b named: {b_named}: no lease");
            assert_eq!(0, registry.take_covered_write_offs(), "b named: {b_named}");
            assert!(
                registry.pending.is_empty(),
                "b named: {b_named}: the wipe took the stock"
            );
        }
    }

    /// Each relayer on a leg is judged against its own death: a SURB minted after A died and before B did is a probe
    /// of A and stock of B, so a counterparty naming both covers both.
    #[test]
    fn a_probe_of_the_deeper_relayer_does_not_bump_the_session() {
        let registry = registry_waiting(THE_WAIT);
        let [a, b] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[a]));
        let health = registry.relayer_health();
        judge_dead(&health, a);
        registry.pending.insert(surb_id(2), pending_through(&[b, a]));
        judge_dead(&health, b);
        let onset = onset_after_the_stock();
        assert!(write_off_with_cover(&registry, names(vec![(a, onset), (b, onset)])).is_empty());
        assert!(registry.covered_pairs.contains_key(&(*SESSION, a)));
        assert!(registry.covered_pairs.contains_key(&(*SESSION, b)));
    }

    /// Each relayer on a leg is judged against its own mark: A in its cooldown (not asked again) does not make the
    /// session bump for a SURB that B owns.
    #[test]
    fn a_relayer_deeper_in_its_cooldown_does_not_bump_a_covered_session() {
        let registry = registry_waiting(THE_WAIT);
        let [a, b] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[b, a]));
        registry.pending.insert(surb_id(2), pending_through(&[b, a]));
        let health = registry.relayer_health();
        judge_dead(&health, a);
        judge_dead(&health, b);
        registry.bumped.insert((*SESSION, a), Instant::now());
        assert!(write_off_with_cover(&registry, names(vec![(b, onset_after_the_stock())])).is_empty());
        assert!(registry.covered_pairs.contains_key(&(*SESSION, b)));
    }

    /// An asked-again pair that owns no stock SURB keeps its marks when the relayer is deeper behind another dead one
    /// whose pair is bumped: the write-off loop would not report the session for it, and the next death must still
    /// count as inside the cooldown.
    #[test]
    fn an_asked_again_pair_without_stock_of_its_own_keeps_its_marks() {
        let registry = registry_waiting(THE_WAIT);
        let [a, b, alive] = [(); 3].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[b, a]));
        registry.pending.insert(surb_id(2), pending_through(&[b, a]));
        registry.pending.insert(surb_id(3), pending_through(&[alive]));
        let health = registry.relayer_health();
        judge_dead(&health, a);
        judge_dead(&health, b);
        registry.bumped.insert((*SESSION, a), Instant::now());
        registry.cover_marks.insert((*SESSION, a));
        registry.bumped.insert((*SESSION, b), Instant::now());
        assert!(write_off_with_cover(&registry, |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Unknown).is_empty());
        assert!(registry.cover_marks.contains(&(*SESSION, a)));
        assert!(registry.bumped.contains_key(&(*SESSION, a)));
    }

    // -- two-hop return paths: the relayer first on some stock SURBs and deeper on others

    /// A two-hop stock of one session: `first` SURBs with the relayer first (seeds from 1), `deeper` with it second
    /// (from 50), `others` through `alive` alone (from 100); `says` is what the counterparty says, `over` the hop the
    /// verdict is about.
    struct TwoHop {
        recorder: SurbTelemetryCodec<()>,
        dead: OffchainPublicKey,
        says: Arc<parking_lot::Mutex<Cover>>,
    }

    impl TwoHop {
        fn new(first: u8, deeper: u8, others: u8, over: Option<Hop>, says: Cover) -> Self {
            Self::with_wait(first, deeper, others, over, says, Duration::ZERO)
        }

        fn with_wait(first: u8, deeper: u8, others: u8, over: Option<Hop>, says: Cover, wait: Duration) -> Self {
            let (graph, _me, _peers) = graph_with(0);
            let recorder = {
                let me = *graph.identity();
                SurbTelemetryCodec::new(
                    (),
                    me,
                    path_slots_of(graph),
                    SurbRoundTripRegistry::default().with_notice_wait(wait),
                )
            };
            let [dead, alive] = [(); 2].map(|_| key());
            let pending = &recorder.registry.pending;
            for seed in 0..first {
                pending.insert(surb_id(1 + seed), pending_through(&[dead, alive]));
            }
            for seed in 0..deeper {
                pending.insert(surb_id(50 + seed), pending_through(&[alive, dead]));
            }
            for seed in 0..others {
                pending.insert(surb_id(100 + seed), pending_through(&[alive]));
            }
            let health = recorder.registry.relayer_health();
            judge_dead(&health, dead);
            if let Some(hop) = over {
                health.dead_over.insert(dead, hop);
            }
            Self {
                recorder,
                dead,
                says: Arc::new(parking_lot::Mutex::new(says)),
            }
        }

        fn registry(&self) -> &SurbRoundTripRegistry {
            &self.recorder.registry
        }

        fn pass(&self) -> Vec<HoprPseudonym> {
            let says = self.says.clone();
            write_off_with_cover(self.registry(), move |_, _| *says.lock())
        }

        fn pending(&self, seeds: std::ops::Range<u8>) -> usize {
            seeds
                .filter(|seed| self.registry().pending.contains_key(&surb_id(*seed)))
                .count()
        }

        fn named() -> Cover {
            Cover::Named {
                first: onset_after_the_stock(),
                last: onset_after_the_stock(),
            }
        }
    }

    /// O1. A verdict on a relayer the counterparty names, first on 4 stock SURBs and deeper on 6: the session is bumped
    /// with its whole stock; no lease, covered write-off, wait or pause.
    #[test]
    fn a_verdict_about_any_hop_bumps_when_the_relayer_is_deeper_on_some_stock() {
        for over in [Some(Hop::FromReplier), Some(Hop::FromRelayer), None] {
            let case = TwoHop::new(4, 6, 10, over, TwoHop::named());
            assert_eq!(vec![*SESSION], case.pass(), "{over:?}: reached");
            let registry = case.registry();
            assert!(registry.covered_pairs.is_empty(), "{over:?}: no lease");
            assert_eq!(0, registry.take_covered_write_offs(), "{over:?}: no covered write-off");
            assert!(registry.take_pause_events().is_empty(), "{over:?}: no pause event");
            assert!(registry.waiting_pairs.is_empty(), "{over:?}: no wait");
            assert_eq!(
                0,
                case.pending(1..5) + case.pending(50..56),
                "{over:?}: the wipe took the stock"
            );
        }
    }

    /// O2. As O1 with the relayer deeper ONLY (no stock SURB with it first): reached, whatever the counterparty says.
    #[test]
    fn a_verdict_on_a_relayer_held_deeper_only_bumps() {
        for says in [TwoHop::named(), Cover::Capable, Cover::Unknown] {
            let case = TwoHop::with_wait(0, 6, 10, Some(Hop::FromReplier), says, Duration::from_secs(3));
            assert_eq!(vec![*SESSION], case.pass(), "{says:?}: reached");
            let registry = case.registry();
            assert!(registry.covered_pairs.is_empty(), "{says:?}: no lease");
            assert_eq!(0, registry.take_covered_write_offs());
            assert!(registry.take_pause_events().is_empty(), "{says:?}: no pause");
            assert!(registry.waiting_pairs.is_empty(), "{says:?}: no wait");
            assert_eq!(0, case.pending(50..56), "{says:?}: the wipe took the stock");
        }
    }

    /// O3a. The notice wait is bounded: `Duration::MAX` stores the maximum and a pass that waits does not overflow.
    #[test]
    fn an_unbounded_notice_wait_is_clamped_and_a_waiting_pass_does_not_panic() {
        use crate::config::MAX_RETURN_RELAYER_NOTICE_WAIT;
        let registry = SurbRoundTripRegistry::default().with_notice_wait(Duration::MAX);
        assert_eq!(MAX_RETURN_RELAYER_NOTICE_WAIT, registry.notice_wait);

        let case = TwoHop::with_wait(4, 0, 10, Some(Hop::FromReplier), Cover::Capable, Duration::MAX);
        let before = Instant::now();
        assert!(case.pass().is_empty(), "the pair waits");
        let events = case.registry().take_pause_events();
        assert!(
            matches!(events.as_slice(), [PauseEvent::Pause { until, .. }] if *until <= before + MAX_RETURN_RELAYER_NOTICE_WAIT + Duration::from_secs(1)),
            "{events:?}"
        );
    }

    /// O3. As O1 with a counterparty that has shown the capability and a notice wait: nothing waits, no `Pause`; the
    /// session is reached in the first pass.
    #[test]
    fn a_verdict_with_the_relayer_deeper_on_some_stock_does_not_wait_for_a_notice() {
        let case = TwoHop::with_wait(4, 6, 10, Some(Hop::FromReplier), Cover::Capable, Duration::from_secs(3));
        assert_eq!(vec![*SESSION], case.pass(), "reached in the first pass");
        assert!(case.registry().take_pause_events().is_empty(), "no Pause");
        assert!(case.registry().waiting_pairs.is_empty());
    }

    /// O4. The relayer first on all the stock, for each kind of verdict: asked, and named it is covered: no bump, only
    /// the relayer's SURBs leave `pending`, nothing counted.
    #[test]
    fn a_relayer_first_on_all_the_stock_is_covered_whatever_hop_the_verdict_is_about() {
        for over in [Some(Hop::FromReplier), Some(Hop::FromRelayer), None] {
            let case = TwoHop::new(4, 0, 10, over, TwoHop::named());
            assert!(case.pass().is_empty(), "{over:?}: covered, no bump");
            assert_eq!(0, case.pending(1..5), "{over:?}: the relayer's SURBs left pending");
            assert_eq!(10, case.pending(100..110), "{over:?}: the rest of the stock stays");
            assert!(case.registry().written_off.is_empty(), "{over:?}: nothing counted");
            assert_eq!(
                Some((4, 14)),
                case.registry()
                    .covered_pairs
                    .get(&(*SESSION, case.dead))
                    .map(|lease| (lease.through, lease.stock)),
                "{over:?}: a lease"
            );
            assert_eq!(1, case.registry().take_covered_write_offs());
        }
    }

    /// O5. A covered all-first pair, and a later pass finds a stock SURB with the relayer deeper (minted before the
    /// death): counted like any written-off stock, and nothing is bumped (the pair is marked).
    #[test]
    fn a_deeper_stock_surb_found_after_the_cover_is_counted_and_bumps_nothing() -> anyhow::Result<()> {
        let case = TwoHop::new(4, 0, 10, Some(Hop::FromReplier), TwoHop::named());
        assert!(case.pass().is_empty(), "covered");
        let alive = key();
        case.registry().pending.insert(
            surb_id(50),
            PendingSurb {
                minted_at: ago(Duration::from_secs(5))?,
                ..pending_through(&[alive, case.dead])
            },
        );
        assert!(case.pass().is_empty(), "no bump");
        assert!(!case.registry().pending.contains_key(&surb_id(50)), "written off");
        let counted = case
            .registry()
            .written_off
            .get(&*SESSION)
            .and_then(|session| session.get(&case.dead).map(VecDeque::len));
        assert_eq!(Some(1), counted, "counted like any written-off stock");
        assert_eq!(
            1,
            case.registry().take_covered_write_offs(),
            "the cover of the first pass only"
        );
        assert!(case.registry().covered_pairs.contains_key(&(*SESSION, case.dead)));
        Ok(())
    }

    /// O6. Two pairs of one session in one pass: relayer X first on all its stock and named, relayer Y deeper on some:
    /// the session bumps and X's cover is not taken.
    #[test]
    fn a_pair_with_deeper_stock_makes_the_session_bump_and_the_other_cover_is_not_taken() {
        let registry = SurbRoundTripRegistry::default();
        let [x, y, alive] = [(); 3].map(|_| key());
        for seed in 0..4 {
            registry.pending.insert(surb_id(1 + seed), pending_through(&[x, alive]));
        }
        for seed in 0..3 {
            registry
                .pending
                .insert(surb_id(20 + seed), pending_through(&[y, alive]));
        }
        for seed in 0..3 {
            registry
                .pending
                .insert(surb_id(50 + seed), pending_through(&[alive, y]));
        }
        for seed in 0..10 {
            registry.pending.insert(surb_id(100 + seed), pending_through(&[alive]));
        }
        let health = registry.relayer_health();
        judge_dead(&health, x);
        judge_dead(&health, y);
        health.dead_over.insert(y, Hop::FromReplier);
        let covered = names(vec![(x, onset_after_the_stock()), (y, onset_after_the_stock())]);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, &covered),
            "the session bumps"
        );
        assert!(registry.covered_pairs.is_empty(), "X's cover is not taken");
        assert_eq!(0, registry.take_covered_write_offs());
        assert!(registry.pending.is_empty(), "the wipe took the whole stock");
    }

    /// With the relayer deeper on some stock and the counterparty having said nothing: bumped at once, as before.
    #[test]
    fn a_verdict_the_counterparty_says_nothing_about_bumps_at_once_with_deeper_stock() {
        let case = TwoHop::new(4, 6, 10, Some(Hop::FromReplier), Cover::Unknown);
        assert_eq!(vec![*SESSION], case.pass());
    }

    /// Through `write_off`: the last notice at the onset plus `HOLD_MAX`, the covering pass 19 s after the onset. The
    /// lease starts at the last notice, not the pass, so the next pass must not make it final.
    #[test]
    fn a_lease_starts_at_the_last_notice_and_not_at_the_covering_pass() -> anyhow::Result<()> {
        let registry = SurbRoundTripRegistry::default();
        let dead = key();
        for seed in 1..=4 {
            registry.pending.insert(surb_id(seed), pending_through(&[dead]));
        }
        judge_dead(&registry.relayer_health(), dead);
        let onset = ago(Duration::from_secs(19))?;
        let last = onset + HOLD_MAX;
        assert!(
            last + Duration::from_secs(1) < Instant::now(),
            "the last notice is in the past"
        );
        assert!(HOLD_MAX < LEASE_FINAL_AFTER && Duration::from_secs(19) >= LEASE_FINAL_AFTER);
        let says = move |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Named { first: onset, last };

        assert!(write_off_with_cover(&registry, says).is_empty(), "covered");
        let (lease_last, settled) = registry
            .covered_pairs
            .get(&(*SESSION, dead))
            .map(|lease| (lease.last_named, lease.settled))
            .context("a lease")?;
        assert_eq!(last, lease_last, "the lease starts at the last notice");
        assert!(!settled);

        assert!(write_off_with_cover(&registry, says).is_empty());
        assert!(
            !registry
                .covered_pairs
                .get(&(*SESSION, dead))
                .context("a lease")?
                .settled,
            "named for the hold's cap only: the cover is not final"
        );
        Ok(())
    }

    // -- a pair whose last verdict was covered is asked again at a new death

    /// A pair (`dead`, first on its stock) had a first verdict, covered or bumped; the relayer is revived and dead
    /// again with new stock inside `REBUMP_COOLDOWN`; a pass runs with what `says` has.
    struct Again {
        registry: SurbRoundTripRegistry,
        dead: OffchainPublicKey,
        alive: OffchainPublicKey,
        says: Arc<parking_lot::Mutex<HashMap<OffchainPublicKey, Cover>>>,
        /// How often the counterparty was asked about `dead`.
        asked: Arc<AtomicUsize>,
    }

    impl Again {
        fn new(first: Cover, wait: Duration) -> Self {
            let registry = SurbRoundTripRegistry::default().with_notice_wait(wait);
            let [dead, alive] = [(); 2].map(|_| key());
            for seed in 1..=4 {
                registry.pending.insert(surb_id(seed), pending_through(&[dead, alive]));
            }
            for seed in 0..10 {
                registry.pending.insert(surb_id(100 + seed), pending_through(&[alive]));
            }
            judge_dead(&registry.relayer_health(), dead);
            let this = Self {
                registry,
                dead,
                alive,
                says: Default::default(),
                asked: Default::default(),
            };
            this.says.lock().insert(dead, first);
            let reached = this.pass();
            match first {
                Cover::Named { .. } => {
                    assert!(reached.is_empty(), "the first verdict is covered");
                    assert!(this.registry.cover_marks.contains(&(*SESSION, dead)));
                    this.edit(|lease| lease.settled = true);
                }
                _ => {
                    assert_eq!(vec![*SESSION], reached, "the first verdict bumps");
                    assert!(!this.registry.cover_marks.contains(&(*SESSION, dead)));
                }
            }
            this.registry.prune_covered_ids();
            this.registry.take_covered_write_offs();
            this.registry.take_pause_events();
            this.asked.store(0, Ordering::Relaxed);
            this
        }

        fn edit(&self, change: impl FnOnce(&mut CoverLease)) {
            change(
                &mut self
                    .registry
                    .covered_pairs
                    .get_mut(&(*SESSION, self.dead))
                    .expect("a covered pair"),
            );
        }

        fn lease(&self) -> Option<CoverLease> {
            self.registry
                .covered_pairs
                .get(&(*SESSION, self.dead))
                .map(|lease| lease.clone())
        }

        /// A reply revived the relayer, and a flush ran.
        fn revive(&self) {
            self.take_down(self.dead);
            self.registry.age_write_offs();
        }

        fn take_down(&self, relayer: OffchainPublicKey) {
            let health = self.registry.relayer_health();
            health.dead.remove(&relayer);
            health.confirmed.remove(&relayer);
            health.known_dead_since.remove(&relayer);
            health.dead_over.remove(&relayer);
        }

        /// New stock through the relayer, `first` SURBs with it first and `deeper` with it second, and its verdict
        /// again, as a new death.
        fn die_again(&self, first: u8, deeper: u8) {
            let pending = &self.registry.pending;
            for seed in 0..first {
                pending.insert(surb_id(10 + seed), pending_through(&[self.dead, self.alive]));
            }
            for seed in 0..deeper {
                pending.insert(surb_id(30 + seed), pending_through(&[self.alive, self.dead]));
            }
            judge_dead(&self.registry.relayer_health(), self.dead);
        }

        /// As `die_again`, with the death `age` old (its stock minted before it), so that a wait that ran out inside
        /// this death can be set up with explicit instants.
        fn die_again_aged(&self, first: u8, deeper: u8, age: Duration) {
            let pending = &self.registry.pending;
            let minted_at = Instant::now() - age - Duration::from_millis(2);
            for seed in 0..first {
                pending.insert(
                    surb_id(10 + seed),
                    PendingSurb {
                        minted_at,
                        ..pending_through(&[self.dead, self.alive])
                    },
                );
            }
            for seed in 0..deeper {
                pending.insert(
                    surb_id(30 + seed),
                    PendingSurb {
                        minted_at,
                        ..pending_through(&[self.alive, self.dead])
                    },
                );
            }
            let health = self.registry.relayer_health();
            judge_dead(&health, self.dead);
            health.known_dead_since.insert(self.dead, Instant::now() - age);
        }

        fn say(&self, relayer: OffchainPublicKey, cover: Cover) {
            self.says.lock().insert(relayer, cover);
        }

        fn pass(&self) -> Vec<HoprPseudonym> {
            let says = self.says.clone();
            let asked = self.asked.clone();
            let dead = self.dead;
            write_off_with_cover(&self.registry, move |_, relayer| {
                if *relayer == dead {
                    asked.fetch_add(1, Ordering::Relaxed);
                }
                says.lock().get(relayer).copied().unwrap_or(Cover::Unknown)
            })
        }

        fn counted(&self) -> usize {
            self.registry
                .written_off
                .get(&*SESSION)
                .and_then(|session| session.get(&self.dead).map(VecDeque::len))
                .unwrap_or(0)
        }

        fn pending_of(&self, seeds: std::ops::Range<u8>) -> usize {
            seeds
                .filter(|seed| self.registry.pending.contains_key(&surb_id(*seed)))
                .count()
        }
    }

    /// A1. Cover, settled lease, revival, dead again inside the cooldown with new stock, named: covered again with a
    /// new lease, nothing counted, no session reached.
    #[test]
    fn a_pair_covered_before_is_covered_again_at_a_new_death() -> anyhow::Result<()> {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.revive();
        assert!(case.lease().is_none(), "the lease went with the death");
        assert!(
            case.registry.cover_marks.contains(&(*SESSION, case.dead)),
            "the mark stays"
        );
        case.die_again(4, 0);

        assert!(case.pass().is_empty(), "no session reached");
        assert_eq!(0, case.counted(), "nothing counted");
        let lease = case.lease().context("a new lease")?;
        assert!(!lease.settled);
        assert_eq!(
            Some(lease.death),
            case.registry.relayer_health().known_dead_since(&case.dead)
        );
        assert_eq!(0, case.pending_of(10..14), "the SURBs left pending");
        assert!((10..14).all(|seed| case.registry.written_off_legs.contains_key(&surb_id(seed))));
        assert_eq!(1, case.registry.take_covered_write_offs());
        assert!(
            case.registry.cover_marks.contains(&(*SESSION, case.dead)),
            "the mark is renewed"
        );
        assert_eq!(10, case.pending_of(100..110), "the healthy stock stays");
        Ok(())
    }

    /// A2. As A1 with a counterparty that has shown the capability only: the pair waits (SURBs pending, one `Pause`),
    /// then it is named: covered, a `Resume`.
    #[test]
    fn a_pair_covered_before_waits_for_the_notice_at_a_new_death_and_is_then_covered() {
        let case = Again::new(TwoHop::named(), Duration::from_secs(3));
        case.revive();
        case.die_again(4, 0);
        case.say(case.dead, Cover::Capable);

        assert!(case.pass().is_empty());
        assert_eq!(4, case.pending_of(10..14), "the SURBs stay pending");
        assert!(case.lease().is_none());
        assert!(matches!(
            case.registry.take_pause_events().as_slice(),
            [PauseEvent::Pause { .. }]
        ));
        assert!(case.registry.waiting_pairs.contains_key(&(*SESSION, case.dead)));
        assert!(case.pass().is_empty());
        assert!(case.registry.take_pause_events().is_empty(), "no second Pause");

        case.say(case.dead, TwoHop::named());
        assert!(case.pass().is_empty(), "named: covered");
        assert!(case.lease().is_some());
        assert_eq!(0, case.pending_of(10..14));
        assert_eq!(
            vec![PauseEvent::Resume { session: *SESSION }],
            case.registry.take_pause_events()
        );
        assert_eq!(0, case.counted());
    }

    /// A3. As A2, the wait runs out: the stock is counted, no session reached, no second `Pause`; a second named pair
    /// of the session is still covered.
    #[test]
    fn a_pair_covered_before_whose_wait_ran_out_is_counted_and_bumps_nothing() -> anyhow::Result<()> {
        let wait = Duration::from_secs(3);
        let case = Again::new(TwoHop::named(), wait);
        let second = key();
        for seed in 0..3 {
            case.registry
                .pending
                .insert(surb_id(60 + seed), pending_through(&[second, case.alive]));
        }
        case.revive();
        case.die_again_aged(4, 0, wait + Duration::from_millis(10));
        judge_dead(&case.registry.relayer_health(), second);
        case.say(case.dead, Cover::Capable);
        case.say(second, TwoHop::named());
        case.registry.take_pause_events();
        assert!(case.pass().is_empty(), "waiting; the second pair is covered");
        assert!(case.registry.covered_pairs.contains_key(&(*SESSION, second)));
        assert!(matches!(
            case.registry.take_pause_events().as_slice(),
            [PauseEvent::Pause { .. }]
        ));

        // The wait runs out; the second pair was handled in the first pass.
        case.registry
            .waiting_pairs
            .insert((*SESSION, case.dead), ago(wait + Duration::from_millis(1))?);
        let third = key();
        for seed in 0..3 {
            case.registry
                .pending
                .insert(surb_id(70 + seed), pending_through(&[third, case.alive]));
        }
        judge_dead(&case.registry.relayer_health(), third);
        case.say(third, TwoHop::named());
        assert!(case.pass().is_empty(), "no session reached");
        assert_eq!(4, case.counted(), "the counted write-off of today");
        assert!(case.lease().is_none());
        assert!(
            case.registry.covered_pairs.contains_key(&(*SESSION, third)),
            "the pair named in the same pass is covered"
        );
        assert!(case.registry.take_pause_events().is_empty(), "no second Pause");
        Ok(())
    }

    /// A4. `Unknown` counterparty: counted at once, as today; nothing bumped, no wait.
    #[test]
    fn a_pair_covered_before_is_counted_at_once_when_the_counterparty_says_nothing() {
        let case = Again::new(TwoHop::named(), Duration::from_secs(3));
        case.revive();
        case.die_again(4, 0);
        case.say(case.dead, Cover::Unknown);
        assert!(case.pass().is_empty(), "no session reached");
        assert_eq!(4, case.counted());
        assert!(case.lease().is_none());
        assert!(case.registry.take_pause_events().is_empty());
        assert!(case.registry.waiting_pairs.is_empty());
        assert_eq!(0, case.registry.take_covered_write_offs());
    }

    /// A5. A pair marked by a real bump, revived, dead again inside the cooldown, the counterparty naming it: counted
    /// as today, not asked (no wait, no cover).
    #[test]
    fn a_pair_marked_by_a_bump_is_not_asked_again() {
        let case = Again::new(Cover::Unknown, Duration::from_secs(3));
        case.registry
            .pending
            .insert(surb_id(100), pending_through(&[case.alive]));
        case.revive();
        case.die_again(4, 0);
        case.say(case.dead, TwoHop::named());
        assert!(case.pass().is_empty());
        assert_eq!(0, case.asked.load(Ordering::Relaxed), "not asked");
        assert_eq!(4, case.counted());
        assert!(case.lease().is_none());
        assert!(case.registry.take_pause_events().is_empty());
        assert_eq!(0, case.registry.take_covered_write_offs());
    }

    /// A6. A pair whose lease was withdrawn (which bumps the session), then as A5: not asked.
    #[test]
    fn a_pair_whose_lease_was_withdrawn_is_not_asked_again() {
        let case = Again::new(TwoHop::named(), Duration::from_secs(3));
        case.edit(|lease| {
            lease.settled = false;
            lease.last_named = Instant::now() - Duration::from_secs(20);
            lease.others = 100;
        });
        case.registry.prune_covered_ids();
        case.say(case.dead, Cover::Unknown);
        assert_eq!(vec![*SESSION], case.pass(), "withdrawn: the session is bumped");
        assert!(case.lease().is_none());
        assert!(!case.registry.cover_marks.contains(&(*SESSION, case.dead)));

        case.revive();
        case.die_again(4, 0);
        case.say(case.dead, TwoHop::named());
        case.asked.store(0, Ordering::Relaxed);
        assert!(case.pass().is_empty());
        assert_eq!(0, case.asked.load(Ordering::Relaxed), "not asked");
        assert_eq!(4, case.counted());
        assert!(case.lease().is_none());
        assert!(case.registry.take_pause_events().is_empty());
    }

    /// A7. A lease made by an asked-again cover withdraws and bumps like any other.
    #[test]
    fn a_lease_made_by_an_asked_again_cover_withdraws_and_bumps_like_any_other() {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.revive();
        case.die_again(4, 0);
        assert!(case.pass().is_empty());
        assert!(case.lease().is_some());
        case.edit(|lease| {
            lease.last_named = Instant::now() - Duration::from_secs(20);
            lease.others = 100;
        });
        case.say(case.dead, Cover::Unknown);
        assert_eq!(vec![*SESSION], case.pass(), "withdrawn: the session is bumped");
        assert!(case.lease().is_none());
        assert_eq!(1, case.registry.take_covered_withdrawals());
        assert!(!case.registry.cover_marks.contains(&(*SESSION, case.dead)));
    }

    /// A8. The death rule: a relayer revived and judged again before `age_write_offs` runs does not keep its old
    /// lease, though it is known dead all the time; the pair is then asked again.
    #[test]
    fn a_relayer_judged_again_between_two_passes_does_not_keep_the_old_lease() -> anyhow::Result<()> {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        let old = case.lease().context("a lease")?.death;
        case.take_down(case.dead);
        case.die_again(4, 0);
        let health = case.registry.relayer_health();
        health.known_dead_since.insert(case.dead, old + Duration::from_secs(1));
        assert!(health.is_known_dead(&case.dead));
        case.registry.age_write_offs();
        assert!(case.lease().is_none(), "the lease belonged to the old death");
        assert!(case.registry.bumped.contains_key(&(*SESSION, case.dead)));
        assert!(case.registry.cover_marks.contains(&(*SESSION, case.dead)));

        assert!(case.pass().is_empty());
        assert_eq!(1, case.asked.load(Ordering::Relaxed), "asked again");
        assert_eq!(
            Some(old + Duration::from_secs(1)),
            case.lease().map(|lease| lease.death)
        );
        Ok(())
    }

    /// A9. No cover flag is left after a bump of the session (also for its other relayer's pair), after the mark ages
    /// out, after `forget_session`, and after `write_off_pending`.
    #[test]
    fn no_cover_flag_outlives_its_mark_or_a_bump_of_the_session() -> anyhow::Result<()> {
        let pair = |case: &Again| (*SESSION, case.dead);

        let case = Again::new(TwoHop::named(), Duration::ZERO);
        let other = key();
        case.registry
            .pending
            .insert(surb_id(80), pending_through(&[other, case.alive]));
        judge_dead(&case.registry.relayer_health(), other);
        case.say(other, Cover::Unknown);
        assert_eq!(
            vec![*SESSION],
            case.pass(),
            "the other relayer's verdict bumps the session"
        );
        assert!(
            case.registry.cover_marks.is_empty(),
            "every mark of the session is a bump's now"
        );
        assert!(case.registry.covered_pairs.is_empty(), "and its leases are gone");
        assert!(case.registry.bumped.contains_key(&pair(&case)), "the mark itself stays");

        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.revive();
        assert!(case.registry.cover_marks.contains(&pair(&case)));
        for mut entry in case.registry.bumped.iter_mut() {
            *entry.value_mut() = ago(REBUMP_COOLDOWN + Duration::from_secs(1))?;
        }
        case.registry.age_write_offs();
        assert!(case.registry.bumped.is_empty() && case.registry.cover_marks.is_empty());

        let case = Again::new(TwoHop::named(), Duration::ZERO);
        assert!(case.registry.cover_marks.contains(&pair(&case)));
        case.registry.forget_session(&SESSION);
        assert!(case.registry.cover_marks.is_empty());

        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.registry
            .write_off_pending(&SESSION, Instant::now() + Duration::from_secs(1));
        assert!(case.registry.cover_marks.is_empty() && case.registry.covered_pairs.is_empty());
        Ok(())
    }

    /// A9b. A lease that outlives an advance of its session must not withdraw into a second one: the death is
    /// charged once.
    #[test]
    fn a_withdrawal_after_an_advance_of_the_session_does_not_advance_it_again() -> anyhow::Result<()> {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.edit(|lease| {
            lease.settled = false;
            lease.others = 100;
        });
        case.registry.prune_covered_ids();
        case.say(
            case.dead,
            Cover::Ended {
                first: ago(Duration::from_secs(1))?,
                last: ago(Duration::from_secs(1))?,
            },
        );
        let other = key();
        case.registry
            .pending
            .insert(surb_id(80), pending_through(&[other, case.alive]));
        judge_dead(&case.registry.relayer_health(), other);
        case.say(other, Cover::Unknown);
        assert_eq!(vec![*SESSION], case.pass(), "the other relayer bumps the session");
        assert!(case.lease().is_none(), "the advance took the lease");

        case.say(
            case.dead,
            Cover::Ended {
                first: ago(Duration::from_secs(10))?,
                last: ago(Duration::from_secs(10))?,
            },
        );
        assert!(case.pass().is_empty(), "no second advance");
        assert_eq!(0, case.registry.take_covered_withdrawals());
        Ok(())
    }

    /// A9c. A session the pass advances gets no cover for another of its pairs in the same pass.
    #[test]
    fn a_session_advanced_by_a_withdrawal_gets_no_cover_in_the_same_pass() {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        case.edit(|lease| {
            lease.settled = false;
            lease.last_named = Instant::now() - Duration::from_secs(20);
            lease.others = 100;
        });
        case.registry.prune_covered_ids();
        case.say(case.dead, Cover::Unknown);
        let second = key();
        case.registry
            .pending
            .insert(surb_id(80), pending_through(&[second, case.alive]));
        judge_dead(&case.registry.relayer_health(), second);
        case.say(second, TwoHop::named());
        assert_eq!(vec![*SESSION], case.pass(), "the withdrawal advances the session");
        assert!(case.registry.covered_pairs.is_empty(), "no lease for the second pair");
        assert!(case.registry.cover_marks.is_empty(), "no mark");
        assert_eq!(0, case.registry.take_covered_write_offs(), "no cover counted");
    }

    /// A covered pair whose lease stands (the same death) is not asked again when a late stock SURB of that death turns
    /// up: the lease is kept as it is and no second cover is counted.
    #[test]
    fn a_covered_pair_with_a_standing_lease_is_not_asked_again_for_a_late_stock_surb() -> anyhow::Result<()> {
        let case = Again::new(TwoHop::named(), Duration::ZERO);
        let since = case
            .registry
            .relayer_health()
            .known_dead_since(&case.dead)
            .context("dead")?;
        case.registry.pending.insert(
            surb_id(40),
            PendingSurb {
                minted_at: since - Duration::from_secs(1),
                ..pending_through(&[case.dead, case.alive])
            },
        );
        assert!(case.pass().is_empty());
        assert_eq!(0, case.asked.load(Ordering::Relaxed), "not asked");
        assert!(case.lease().context("lease")?.settled, "the old lease stands");
        assert_eq!(0, case.registry.take_covered_write_offs(), "no second cover");
        Ok(())
    }

    /// A10. An asked-again pair with the relayer deeper on one new SURB does not qualify: no ask, wait or pause, the
    /// session is reached and a second named pair loses its cover.
    #[test]
    fn an_asked_again_pair_with_deeper_stock_bumps_the_session() {
        // Alone, and with a second pair of the session that is named in the same pass; with the pair first on some new
        // SURBs as well, and with it deeper only.
        for (with_second, first_stock) in [(false, 3), (true, 3), (false, 0), (true, 0)] {
            let case = Again::new(TwoHop::named(), Duration::from_secs(3));
            let second = key();
            if with_second {
                for seed in 0..3 {
                    case.registry
                        .pending
                        .insert(surb_id(60 + seed), pending_through(&[second, case.alive]));
                }
            }
            case.revive();
            case.die_again(first_stock, 1);
            if with_second {
                judge_dead(&case.registry.relayer_health(), second);
                case.say(second, TwoHop::named());
            }
            case.say(case.dead, TwoHop::named());
            assert_eq!(vec![*SESSION], case.pass(), "{with_second}: the session is reached");
            assert_eq!(0, case.asked.load(Ordering::Relaxed), "{with_second}: not asked");
            assert!(
                case.registry.pending.is_empty(),
                "{with_second}: the whole stock is written off"
            );
            assert!(case.lease().is_none());
            assert!(
                !case.registry.covered_pairs.contains_key(&(*SESSION, second)),
                "{with_second}: the session's other pair does not keep its cover"
            );
            assert_eq!(0, case.registry.take_covered_write_offs());
            assert!(case.registry.take_pause_events().is_empty(), "{with_second}: no wait");
            assert!(case.registry.waiting_pairs.is_empty());
            assert!(
                case.registry.cover_marks.is_empty(),
                "{with_second}: the cover flag is gone"
            );
            assert!(
                case.registry.bumped.contains_key(&(*SESSION, case.dead)),
                "{with_second}: the pair is marked by a bump now"
            );
        }
    }

    /// R1-B. An asked-again pair waits once per death; a third death waits (one `Pause`) and a notice covers it (one
    /// `Resume`); a pass after the run-out pushes no second `Pause`.
    #[test]
    fn an_asked_again_pair_waits_once_per_death() -> anyhow::Result<()> {
        let wait = Duration::from_secs(3);
        let case = Again::new(TwoHop::named(), wait);
        case.revive();
        case.die_again_aged(4, 0, wait + Duration::from_millis(10));
        case.say(case.dead, Cover::Capable);
        assert!(case.pass().is_empty());
        assert_eq!(1, case.registry.take_pause_events().len(), "the second death waits");
        case.registry
            .waiting_pairs
            .insert((*SESSION, case.dead), ago(wait + Duration::from_millis(1))?);
        assert!(case.pass().is_empty());
        assert_eq!(4, case.counted(), "the wait ran out: counted");
        assert!(case.pass().is_empty());
        assert!(
            case.registry.take_pause_events().is_empty(),
            "no second Pause within the death"
        );

        case.revive();
        assert!(
            case.registry.waiting_pairs.contains_key(&(*SESSION, case.dead)),
            "the run-out entry is kept past the revival"
        );
        case.die_again(4, 0);
        assert!(case.pass().is_empty());
        assert_eq!(4, case.pending_of(10..14), "it waits: the SURBs stay pending");
        assert!(matches!(
            case.registry.take_pause_events().as_slice(),
            [PauseEvent::Pause { .. }]
        ));
        case.say(case.dead, TwoHop::named());
        assert!(case.pass().is_empty());
        assert!(case.lease().is_some(), "named inside the wait: covered");
        assert_eq!(
            vec![PauseEvent::Resume { session: *SESSION }],
            case.registry.take_pause_events()
        );
        Ok(())
    }

    // -- the bounded wait for a notice

    fn registry_waiting(wait: Duration) -> SurbRoundTripRegistry {
        SurbRoundTripRegistry::default().with_notice_wait(wait)
    }

    const THE_WAIT: Duration = Duration::from_secs(3);

    /// A counterparty that sends notices but has named nothing yet: the verdict waits, its SURBs stay pending and
    /// nothing is written off, counted or reported; a notice meanwhile makes it a covered write-off.
    #[test]
    fn a_verdict_waits_for_the_notice_of_a_counterparty_that_sends_them_and_is_then_covered() {
        let registry = registry_waiting(THE_WAIT);
        let dead = key();
        for seed in 1..=2 {
            registry.pending.insert(surb_id(seed), pending_through(&[dead]));
        }
        judge_dead(&registry.relayer_health(), dead);
        let capable = |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Capable;

        assert!(
            write_off_with_cover(&registry, capable).is_empty(),
            "nothing is reported while waiting"
        );
        assert_eq!(2, registry.pending.len(), "the SURBs stay pending");
        assert!(registry.written_off.is_empty() && registry.bumped.is_empty());
        assert!(registry.waiting_pairs.contains_key(&(*SESSION, dead)));

        assert!(write_off_with_cover(&registry, capable).is_empty());
        assert_eq!(2, registry.pending.len());
        assert_eq!(1, registry.waiting_pairs.len());

        let notice = names(vec![(dead, onset_after_the_stock())]);
        assert!(
            write_off_with_cover(&registry, notice).is_empty(),
            "the notice came: covered, not bumped"
        );
        assert!(registry.pending.is_empty(), "now the purged SURBs leave pending");
        assert!(registry.covered_pairs.contains_key(&(*SESSION, dead)));
        assert!(registry.waiting_pairs.is_empty());
        assert_eq!(1, registry.take_covered_write_offs());
    }

    /// The wait runs out: the session is bumped, once.
    #[test]
    fn a_verdict_whose_wait_ran_out_is_bumped_once() -> anyhow::Result<()> {
        let registry = registry_waiting(THE_WAIT);
        let dead = key();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);
        let capable = |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Capable;

        assert!(write_off_with_cover(&registry, capable).is_empty());
        registry
            .waiting_pairs
            .insert((*SESSION, dead), ago(THE_WAIT + Duration::from_millis(1))?);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, capable),
            "bumped as today"
        );
        assert!(registry.waiting_pairs.is_empty());
        assert!(registry.covered_pairs.is_empty());

        registry.pending.insert(surb_id(2), pending_through(&[dead]));
        assert!(
            write_off_with_cover(&registry, capable).is_empty(),
            "and not a second time"
        );
        Ok(())
    }

    /// No wait without the mark, with the relayer deeper on some stock, or with the wait switched off.
    #[test]
    fn a_verdict_is_bumped_at_once_without_a_reason_to_wait() {
        let capable = |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Capable;
        let [dead, alive] = [(); 2].map(|_| key());

        let registry = registry_waiting(THE_WAIT);
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);
        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, |_, _| Cover::Unknown));

        let registry = registry_waiting(THE_WAIT);
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        registry.pending.insert(surb_id(2), pending_through(&[alive, dead]));
        judge_dead(&registry.relayer_health(), dead);
        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, capable));
        assert!(registry.waiting_pairs.is_empty());

        let registry = registry_waiting(Duration::ZERO);
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&registry.relayer_health(), dead);
        assert_eq!(vec![*SESSION], write_off_with_cover(&registry, capable));
        assert!(registry.waiting_pairs.is_empty());
    }

    /// A relayer revived during the wait is not written off; its wait is kept for `REBUMP_COOLDOWN`: dead, waiting from
    /// t0, revived, dead again at t0 + 2 s, bumped at t0 + `notice_wait`.
    #[test]
    fn a_revival_during_the_wait_does_not_restart_the_wait() -> anyhow::Result<()> {
        let registry = registry_waiting(THE_WAIT);
        let health = registry.relayer_health();
        let dead = key();
        registry.pending.insert(surb_id(1), pending_through(&[dead]));
        judge_dead(&health, dead);
        let capable = |_: &HoprPseudonym, _: &OffchainPublicKey| Cover::Capable;
        assert!(write_off_with_cover(&registry, capable).is_empty());
        let first_ready = *registry
            .waiting_pairs
            .get(&(*SESSION, dead))
            .context("waiting")?
            .value();
        // The wait started 2 s ago.
        registry
            .waiting_pairs
            .insert((*SESSION, dead), first_ready - Duration::from_secs(2));

        health.dead.remove(&dead);
        health.confirmed.remove(&dead);
        health.known_dead_since.remove(&dead);
        assert!(write_off_with_cover(&registry, capable).is_empty());
        assert!(
            registry.pending.contains_key(&surb_id(1)),
            "nothing was written off for a relayer that is not dead"
        );
        assert!(
            registry.waiting_pairs.contains_key(&(*SESSION, dead)),
            "the wait is kept through the revival"
        );

        // Dead again 2 s after t0: the wait goes on from t0, so it has 1 s left, not 3.
        judge_dead(&health, dead);
        assert!(
            write_off_with_cover(&registry, capable).is_empty(),
            "still inside the wait"
        );
        registry
            .waiting_pairs
            .insert((*SESSION, dead), ago(THE_WAIT + Duration::from_millis(1))?);
        assert_eq!(
            vec![*SESSION],
            write_off_with_cover(&registry, capable),
            "bumped when t0 + notice_wait has passed"
        );
        assert!(registry.waiting_pairs.is_empty());

        // After the cooldown a revived relayer's wait is forgotten.
        let other = key();
        registry.pending.insert(surb_id(2), pending_through(&[other]));
        judge_dead(&health, other);
        assert!(write_off_with_cover(&registry, capable).is_empty());
        health.dead.remove(&other);
        health.confirmed.remove(&other);
        health.known_dead_since.remove(&other);
        registry
            .waiting_pairs
            .insert((*SESSION, other), ago(REBUMP_COOLDOWN + Duration::from_secs(1))?);
        registry.age_write_offs();
        assert!(registry.waiting_pairs.is_empty());
        Ok(())
    }

    /// A pair that waits does not keep another covered pair of the session from being covered, and the pair that
    /// bumps takes the whole session as ever.
    #[test]
    fn a_waiting_pair_lets_a_named_pair_of_the_session_be_covered() {
        let registry = registry_waiting(THE_WAIT);
        let [named, waiting] = [(); 2].map(|_| key());
        registry.pending.insert(surb_id(1), pending_through(&[named]));
        registry.pending.insert(surb_id(2), pending_through(&[waiting]));
        judge_dead(&registry.relayer_health(), named);
        judge_dead(&registry.relayer_health(), waiting);
        let onset = onset_after_the_stock();
        let says = move |_: &HoprPseudonym, relayer: &OffchainPublicKey| {
            if *relayer == named {
                Cover::Named {
                    first: onset,
                    last: onset,
                }
            } else {
                Cover::Capable
            }
        };

        assert!(write_off_with_cover(&registry, says).is_empty());
        assert!(registry.covered_pairs.contains_key(&(*SESSION, named)));
        assert!(registry.waiting_pairs.contains_key(&(*SESSION, waiting)));
        assert!(
            registry.pending.contains_key(&surb_id(2)),
            "the waiting pair's SURB stays pending"
        );
        assert!(
            !registry.pending.contains_key(&surb_id(1)),
            "the named pair's SURB left"
        );
    }

    /// The flush's use of the verdicts: a covered session is neither told its stock is gone nor has its generation
    /// advanced; an uncovered one is both.
    #[test]
    fn the_flush_advances_the_generation_of_uncovered_sessions_only() {
        for (covered, expected) in [(true, 0), (false, 1)] {
            let registry = SurbRoundTripRegistry::default();
            let dead = key();
            registry.pending.insert(surb_id(1), pending_through(&[dead]));
            judge_dead(&registry.relayer_health(), dead);
            registry.age_write_offs();
            let onset = onset_after_the_stock();
            let reached = registry.write_off_dead_stock(&cover_predicate(true, move |_, _| {
                if covered {
                    Cover::Named {
                        first: onset,
                        last: onset,
                    }
                } else {
                    Cover::Unknown
                }
            }));

            let (mut wiped, mut bumped, mut forgotten) = (0, 0, 0);
            advance_reached_sessions(
                reached,
                |_| {
                    wiped += 1;
                    true
                },
                |_| {
                    bumped += 1;
                    1
                },
                |_| forgotten += 1,
            );
            assert_eq!(
                (expected, expected, 0),
                (wiped, bumped, forgotten),
                "covered: {covered}"
            );
        }
    }

    #[test]
    #[ignore = "reads the resident set of the process: run it alone"]
    #[cfg(target_os = "linux")]
    fn a_pending_record_should_not_cost_more_than_its_accounted_bytes() -> anyhow::Result<()> {
        assert_budget_covers_resident_memory(pending_to(&[], None, 0))
    }

    #[test]
    #[ignore = "reads the resident set of the process: run it alone"]
    #[cfg(target_os = "linux")]
    fn a_written_off_leg_should_not_cost_more_than_its_accounted_bytes() -> anyhow::Result<()> {
        assert_budget_covers_resident_memory((leg(&[]), Instant::now()))
    }
}
