//! Judges which next hops have stopped answering the packets this node sends them. It is fed the cumulative per-peer
//! totals of the protocol counters once per tick and is pure (no I/O, no clock; time comes in as an [`Instant`]). An
//! answer is an acknowledgment as the counters count it, on receipt and before verification, so a peer that answers
//! garbage is not silent.
//!
//! # Rule
//!
//! A peer's *gap* is the stretch during which a packet sent to it waits for an answer. After every observed answer and
//! every restart (first sight, blind tick, late tick, totals that go down) the gap is *unarmed* and the sent total is
//! recorded; it *arms* at the first tick at which the sent total exceeds the recorded one, so a gap starts at the first
//! unanswered packet. Idle time before that charges nothing and emits nothing. Answers are seen at tick resolution.
//!
//! Only *corroborated* time counts: at every ordinary tick after the arming tick, the interval since the previous tick
//! is added to the gap's `charged` time if another peer is *fresh*, that is, had an answer observed at most `ack_grace`
//! plus `tick` / 2 ago (the half tick absorbs timer jitter). An answer seen at a tick makes its peer fresh at
//! that tick, so a peer that answers after a stale spell corroborates the whole interval in which its answer arrived,
//! and no earlier one: up to [`LATE_TICK_FACTOR`] times `tick`, as a longer interval is a late tick, which charges
//! nothing. `wall` is the time since the arming tick.
//! With `silence_after` = T, `ack_grace` = G and `min_unacked` = N, a peer is judged silent at a tick when all hold:
//!
//! 1. its gap is armed and its charged time is at least T;
//! 2. the gap is *loaded*: at least N packets were sent to it in the gap, at least G before now (`sent_in_gap`), and
//!    sending went on into the second half of the gap: its sent total rose at some tick at or after the arming tick
//!    plus T / 2 (the first such tick is `late_send`), and that tick is at least G before now;
//! 3. another peer is fresh now.
//!
//! N is counted in the gap, not in a window of the last T, so a peer that gets few packets is not asked to be sent
//! more than it is. The load must also be spread, because the acks of an isolated burst can be lost, late
//! (hoprnet#8484) or the burst dropped locally after being counted. With sustained traffic the verdict comes T after
//! arming only when T / 2 plus G is at most T; a larger grace delays it. Not excluded: a healthy peer whose acks lag
//! beyond T behind a burst followed by one more packet in the second half of the gap; its verdict stands until the
//! acks arrive.
//!
//! When no peer has had an answer observed for T (a pause, an uplink outage, an idle node) the node is *blind*: nobody
//! is judged, every gap restarts and every standing verdict *lapses* ([`LapseReason::Blind`]); this says nothing about
//! the peer, which is judged again after T of corroborated silence (the verdict is then *censored*). A verdict lifts at
//! the first tick that sees a new answer from the peer.
//!
//! [`AckSilenceEvent::GapCrossed`] and [`AckSilenceEvent::GapEnded`] report how long healthy relayers stay quiet, so T
//! can be set from data.
//!
//! # Late ticks
//!
//! A tick more than [`LATE_TICK_FACTOR`] times `tick` after the previous one observed nothing in between: it
//! re-baselines the totals (gaps restart), emits [`AckSilenceEvent::TickLate`], checks blindness as any tick does and
//! judges nothing: standing verdicts lift if the peer answered and lapse if the node is blind.
//!
//! # Witnesses
//!
//! With `set_aside` on (it is off by default) the node sets a relayer aside only where another first return relayer of
//! the same stock is answering (see [`super::set_aside`]). Who counts as answering is decided here
//! ([`AckSilenceJudge::witnesses`]): a peer that is fresh at the last tick and has not come out of a silence in the
//! last `2 * silence_after`. A peer comes out of a silence when an answer ends a stretch of at least `silence_after` in
//! which packets were sent to it and none acknowledged; the stretch is followed from the first unanswered packet,
//! through blind and late ticks, and needs neither a verdict nor `min_unacked` packets. So the first peers to answer
//! after a common outage vouch for nobody until the others have had time to follow. A peer that was merely idle counts
//! as soon as it is fresh.
//!
//! The same test decides when a set-aside relayer is taken back. A first answer after a silence only says that the
//! relayer delivered something sent long ago, so the rule waits out `2 * silence_after` after the last answer that
//! ended a silence. It does not measure how old an answer is: a link that delays every datagram by a steady time gives
//! answers without a gap, which the judge cannot tell from a healthy one, so such a relayer is taken back while its
//! answers are still late.
//!
//! A relayer that was sent nothing during an outage has no packet waiting and is a witness at its first answer. This is
//! harmless if every neighbour is sent probe traffic that counts in the totals, so that within an outage of a few
//! seconds each first relayer has packets outstanding.
//!
//! Limit: silences that begin more than about `silence_after` minus the fresh window apart are not a common outage for
//! this guard: the earlier relayer is judged while the later ones still answer, and is set aside.
//!
//! # Memory
//!
//! Per peer: the samples of the last G and the newest older one, and a few scalars (the two instants of the witness
//! rule among them; a dropped peer's unanswered stretch, and its end of a silence while that still counts, are kept
//! in a map bounded with its dropped totals). A peer whose totals stay unchanged for [`idle_retention`] is dropped,
//! verdict and all ([`LapseReason::IdleDrop`]), unless it is retained
//! ([`AckSilenceJudge::retain_peers`]); its last totals are kept so unchanged totals do not bring it back.

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    time::{Duration, Instant},
};

use hopr_api::types::crypto::types::OffchainPublicKey;

use crate::config::ReturnRelayerSilenceConfig;

/// The target of every log line of this feature, here and in [`super::set_aside`], so one filter selects it all.
pub const LOG_TARGET: &str = "hopr_transport::protocol::ack_silence";

/// How long a peer's totals may stay unchanged before it is dropped: [`IDLE_RETENTION_FLOOR`] or three times
/// `silence_after`, if longer.
pub fn idle_retention(cfg: &ReturnRelayerSilenceConfig) -> Duration {
    IDLE_RETENTION_FLOOR.max(cfg.silence_after.saturating_mul(3))
}

/// Gap lengths for which [`AckSilenceEvent::GapCrossed`] is emitted, in increasing order.
pub const GAP_THRESHOLDS: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// Shortest loaded gap that is reported with [`AckSilenceEvent::GapEnded`] when it ends.
pub const GAP_ENDED_MIN: Duration = Duration::from_millis(500);

/// The idle floor of [`idle_retention`].
pub const IDLE_RETENTION_FLOOR: Duration = Duration::from_secs(60);

/// A tick later than this many configured ticks after the previous one is a late tick.
pub const LATE_TICK_FACTOR: u32 = 3;

/// Why a standing verdict lapsed without an answer from the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub enum LapseReason {
    /// The node went blind: nobody was heard for `silence_after`. Says nothing about the peer.
    Blind,
    /// The peer's totals stood still for the idle retention and the judge dropped it.
    IdleDrop,
}

/// What the judge reports at a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckSilenceEvent {
    /// The peer was judged silent.
    BecameSilent {
        peer: OffchainPublicKey,
        /// Packets sent to the peer in the gap, at least `ack_grace` ago, and still unanswered.
        sent_in_gap: u64,
        /// Corroborated time without an answer.
        gap: Duration,
        /// Wall-clock time since the gap began.
        wall: Duration,
        /// The gap began at a restart rather than at an observed answer.
        censored: bool,
        /// Age of the last answer seen from the peer; `None` if it has never been seen to answer.
        last_ack_age: Option<Duration>,
    },
    /// A peer judged silent answered again.
    AnsweringAgain {
        peer: OffchainPublicKey,
        /// Time between the verdict and this answer.
        silent_for: Duration,
    },
    /// A standing verdict was lifted without an answer; see [`LapseReason`].
    VerdictLapsed {
        peer: OffchainPublicKey,
        /// Time between the verdict and its lapse.
        silent_for: Duration,
        /// Why it lapsed.
        reason: LapseReason,
    },
    /// A loaded gap reached one of [`GAP_THRESHOLDS`].
    GapCrossed {
        peer: OffchainPublicKey,
        /// Reached by the corroborated time of the gap.
        threshold: Duration,
        /// Wall-clock time since the gap began.
        wall: Duration,
        /// Packets sent in the gap, at least `ack_grace` ago.
        sent_in_gap: u64,
        /// The gap began at a restart rather than at an observed answer.
        censored: bool,
        /// Age of the last answer seen from the peer; `None` if it has never been seen to answer.
        last_ack_age: Option<Duration>,
    },
    /// A loaded gap of at least [`GAP_ENDED_MIN`] ended with an answer.
    GapEnded {
        peer: OffchainPublicKey,
        /// Corroborated time of the gap.
        gap: Duration,
        /// Wall-clock duration of the gap.
        wall: Duration,
        /// Packets sent in the gap, at least `ack_grace` before its end.
        sent_in_gap: u64,
        /// The gap began at a restart rather than at an observed answer.
        censored: bool,
        /// Age of the last answer before this one; `None` if the peer had never been seen to answer.
        last_ack_age: Option<Duration>,
    },
    /// Nobody was heard for `silence_after`; emitted on the first such tick of a stretch, once somebody was heard.
    WentBlind,
    /// The first tick that hears somebody after a blind stretch.
    SeesAgain {
        /// Time since the first blind tick.
        blind_for: Duration,
    },
    /// The tick came more than [`LATE_TICK_FACTOR`] ticks after the previous one; all gaps restarted.
    TickLate { interval: Duration },
}

/// Logs an event under this module's target. The message starts with `ack silence (shadow):` while the detector only
/// observes (`set_aside` off), else with `ack silence:`.
pub fn log_event(event: &AckSilenceEvent, set_aside: bool) {
    let prefix = if set_aside {
        "ack silence"
    } else {
        "ack silence (shadow)"
    };
    match event {
        AckSilenceEvent::BecameSilent {
            peer,
            sent_in_gap,
            gap,
            wall,
            censored,
            last_ack_age,
        } => tracing::info!(
            %peer,
            sent = sent_in_gap,
            gap_ms = gap.as_millis() as u64,
            wall_ms = wall.as_millis() as u64,
            censored,
            last_ack_age_ms = last_ack_age.map(|d| d.as_millis() as u64),
            "{prefix}: peer judged silent"
        ),
        AckSilenceEvent::AnsweringAgain { peer, silent_for } => tracing::info!(
            %peer,
            silent_for_ms = silent_for.as_millis() as u64,
            "{prefix}: peer answering again"
        ),
        AckSilenceEvent::VerdictLapsed {
            peer,
            silent_for,
            reason,
        } => tracing::info!(
            %peer,
            %reason,
            silent_for_ms = silent_for.as_millis() as u64,
            "{prefix}: verdict lapsed"
        ),
        AckSilenceEvent::GapCrossed {
            peer,
            threshold,
            wall,
            sent_in_gap,
            censored,
            last_ack_age,
        } => tracing::debug!(
            %peer,
            threshold_ms = threshold.as_millis() as u64,
            wall_ms = wall.as_millis() as u64,
            sent = sent_in_gap,
            censored,
            last_ack_age_ms = last_ack_age.map(|d| d.as_millis() as u64),
            "{prefix}: gap crossed"
        ),
        AckSilenceEvent::GapEnded {
            peer,
            gap,
            wall,
            sent_in_gap,
            censored,
            last_ack_age,
        } => tracing::debug!(
            %peer,
            gap_ms = gap.as_millis() as u64,
            wall_ms = wall.as_millis() as u64,
            sent = sent_in_gap,
            censored,
            last_ack_age_ms = last_ack_age.map(|d| d.as_millis() as u64),
            "{prefix}: gap ended"
        ),
        // Debug: an idle node goes blind and sees again every few seconds, which would drown the verdicts.
        AckSilenceEvent::WentBlind => tracing::debug!("{prefix}: node went blind"),
        AckSilenceEvent::SeesAgain { blind_for } => {
            tracing::debug!(blind_for_ms = blind_for.as_millis() as u64, "{prefix}: node sees again")
        }
        AckSilenceEvent::TickLate { interval } => tracing::warn!(
            interval_ms = interval.as_millis() as u64,
            "{prefix}: late tick, gaps restarted"
        ),
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    sent: u64,
}

#[derive(Debug)]
struct PeerState {
    /// Sent totals, oldest first: the samples of the last `ack_grace` and the newest one before.
    history: VecDeque<Sample>,
    last_totals: (u64, u64),
    /// Last tick at which a total changed.
    last_activity: Instant,
    /// Last tick that saw an answer; unlike the gap start it is never a baseline.
    last_ack: Option<Instant>,
    /// Whether an answer was seen at the current tick.
    acked_now: bool,
    /// Whether a packet sent since the restart is waiting for an answer; only an armed gap charges or emits.
    armed: bool,
    /// The tick at which the gap armed (before that, the tick of the restart).
    gap_start: Instant,
    /// The sent total at the restart.
    gap_start_sent: u64,
    /// The time of the gap that another peer could vouch for.
    charged: Duration,
    /// The gap began at a restart, not at an observed answer.
    gap_censored: bool,
    /// How many of [`GAP_THRESHOLDS`] were reported for this gap.
    thresholds_crossed: usize,
    /// The first tick at or after `gap_start + silence_after / 2` at which the sent total rose (see the module doc).
    late_send: Option<Instant>,
    silent_since: Option<Instant>,
    /// Since when packets sent to the peer have gone unacknowledged: set when the total rises with nothing waiting,
    /// cleared by every answer. Unlike the gap it survives blind and late ticks and needs neither `min_unacked`
    /// packets nor a verdict: it is what tells that an answer ends a silence.
    unacked_since: Option<Instant>,
    /// When an answer last ended a silence of at least `silence_after` (see `unacked_since`).
    out_of_silence: Option<Instant>,
}

impl PeerState {
    fn new(now: Instant, sent: u64, acked: u64) -> Self {
        Self {
            history: VecDeque::from([Sample { at: now, sent }]),
            last_totals: (sent, acked),
            last_activity: now,
            last_ack: None,
            acked_now: false,
            armed: false,
            gap_start: now,
            gap_start_sent: sent,
            charged: Duration::ZERO,
            gap_censored: true,
            thresholds_crossed: 0,
            late_send: None,
            silent_since: None,
            unacked_since: None,
            out_of_silence: None,
        }
    }

    fn restart_gap(&mut self, now: Instant, censored: bool) {
        self.armed = false;
        self.gap_start = now;
        self.gap_start_sent = self.last_totals.0;
        self.charged = Duration::ZERO;
        self.gap_censored = censored;
        self.thresholds_crossed = 0;
        self.late_send = None;
    }

    /// The sent total as of `at`: that of the newest sample not after it.
    fn sent_at(&self, at: Option<Instant>) -> Option<u64> {
        let at = at?;
        self.history.iter().rev().find(|s| s.at <= at).map(|s| s.sent)
    }

    /// Packets sent in the current gap at least `ack_grace` before `now`.
    fn sent_in_gap(&self, now: Instant, ack_grace: Duration) -> u64 {
        self.sent_at(now.checked_sub(ack_grace))
            .map_or(0, |sent| sent.saturating_sub(self.gap_start_sent))
    }

    /// The packets waiting in the gap if it is *loaded* at `now`, else `None`: at least `min` sent, and `late_send`
    /// reached, both at least `ack_grace` ago. The one notion of a loaded gap that events and verdict share.
    fn loaded(&self, now: Instant, ack_grace: Duration, min: u64) -> Option<u64> {
        let sent_in_gap = self.sent_in_gap(now, ack_grace);
        let late_send_is_old_enough = self
            .late_send
            .zip(now.checked_sub(ack_grace))
            .is_some_and(|(late, cutoff)| late <= cutoff);
        (sent_in_gap >= min && late_send_is_old_enough).then_some(sent_in_gap)
    }

    /// Age of the last answer seen, if any.
    fn last_ack_age(&self, now: Instant) -> Option<Duration> {
        self.last_ack.map(|at| now.saturating_duration_since(at))
    }

    /// Whether an answer was seen less than `window` ago.
    fn heard_within(&self, now: Instant, window: Duration) -> bool {
        self.last_ack
            .is_some_and(|at| now.saturating_duration_since(at) < window)
    }

    /// Whether an answer was seen at this tick or at most `window` before it.
    fn is_fresh(&self, now: Instant, window: Duration) -> bool {
        self.acked_now
            || self
                .last_ack
                .is_some_and(|at| now.saturating_duration_since(at) <= window)
    }
}

/// Judges from per-peer cumulative totals which peers have stopped answering.
#[derive(Debug)]
pub struct AckSilenceJudge {
    cfg: ReturnRelayerSilenceConfig,
    idle_retention: Duration,
    peers: HashMap<OffchainPublicKey, PeerState>,
    /// The totals of peers dropped as idle, so that unchanged totals do not bring them back: two integers per peer.
    dropped: HashMap<OffchainPublicKey, (u64, u64)>,
    /// The instant of the previous tick.
    last_tick: Option<Instant>,
    /// Whether anybody has been heard since this judge started.
    heard_anybody: bool,
    /// The first blind tick of the current blind stretch.
    blind_since: Option<Instant>,
    /// Whether the tick last observed was blind, late ticks included.
    blind: bool,
    /// Peers that are not dropped as idle (see [`retain_peers`](Self::retain_peers)).
    retained: HashSet<OffchainPublicKey>,
    /// `unacked_since` and `out_of_silence` of peers whose state was dropped or forgotten, for the state they get when
    /// they are tracked again. Bounded with `dropped`, whose peers it is a subset of.
    carried: HashMap<OffchainPublicKey, (Option<Instant>, Option<Instant>)>,
}

impl AckSilenceJudge {
    /// Creates a judge; `cfg.tick` is the interval ticks are fed at, against which late ticks are recognised.
    /// `cfg.enabled` is the caller's business: the judge never reads it.
    pub fn new(cfg: ReturnRelayerSilenceConfig) -> Self {
        Self {
            idle_retention: idle_retention(&cfg),
            cfg,
            peers: HashMap::new(),
            dropped: HashMap::new(),
            last_tick: None,
            heard_anybody: false,
            blind_since: None,
            blind: false,
            retained: HashSet::new(),
            carried: HashMap::new(),
        }
    }

    /// Sets the peers that are not dropped as idle, replacing the previous set; for the peers the node has set aside,
    /// so that an answer in the same tick as their first packet is seen.
    pub fn retain_peers(&mut self, peers: impl IntoIterator<Item = OffchainPublicKey>) {
        self.retained = peers.into_iter().collect();
    }

    /// Forgets the peer, verdict included, without an event; it is tracked afresh when its totals change. What the
    /// witness rule needs is carried over (see `carry`).
    pub fn forget(&mut self, peer: &OffchainPublicKey) {
        if let Some(state) = self.peers.remove(peer) {
            self.dropped.insert(*peer, state.last_totals);
            self.carry(peer, &state);
        }
    }

    /// Remembers how long packets have been waiting at a peer whose state goes, and when an answer last ended a
    /// silence while that still counts (less than `2 * silence_after` before the last tick): the silence it is in, or
    /// has just left, goes on.
    fn carry(&mut self, peer: &OffchainPublicKey, state: &PeerState) {
        let quiet = self.cfg.silence_after.saturating_mul(2);
        let now = self.last_tick;
        let out_of_silence = state
            .out_of_silence
            .filter(|at| now.is_some_and(|now| now.saturating_duration_since(*at) < quiet));
        if state.unacked_since.is_some() || out_of_silence.is_some() {
            self.carried.insert(*peer, (state.unacked_since, out_of_silence));
        }
    }

    /// The corroborated time charged to the peer's current gap.
    #[cfg(test)]
    fn charged(&self, peer: &OffchainPublicKey) -> Option<Duration> {
        self.peers.get(peer).map(|s| s.charged)
    }

    /// Whether an answer from the peer was seen at the tick just observed, on a late tick as well.
    pub fn answered_now(&self, peer: &OffchainPublicKey) -> bool {
        self.peers.get(peer).is_some_and(|s| s.acked_now)
    }

    /// How recent an answer must be for a peer to count as *fresh*: `ack_grace` plus half a tick.
    fn fresh_window(&self) -> Duration {
        self.cfg.ack_grace + self.cfg.tick / 2
    }

    /// The peers that are fresh at the tick last observed: an answer seen then, or at most `ack_grace` plus half a tick
    /// before it (the notion of corroboration in the module doc). Empty before the first tick and at a blind tick.
    pub fn fresh_peers(&self) -> impl Iterator<Item = &OffchainPublicKey> {
        let (now, window) = (self.last_tick, self.fresh_window());
        let blind = self.blind;
        self.peers
            .iter()
            .filter(move |(_, state)| !blind && now.is_some_and(|now| state.is_fresh(now, window)))
            .map(|(peer, _)| peer)
    }

    /// The peers whose answers can vouch for a stock of SURBs when another relayer of it is set aside: the
    /// [fresh](Self::fresh_peers) ones that have not come out of a silence in the last `2 * silence_after`, that is,
    /// whose answer did not end a stretch of at least `silence_after` with packets sent and none acknowledged (a
    /// verdict and `min_unacked` are not needed). A peer that was merely idle counts as soon as it is fresh. See
    /// the module doc, "Witnesses".
    pub fn witnesses(&self) -> impl Iterator<Item = &OffchainPublicKey> {
        let (now, quiet) = (self.last_tick, self.cfg.silence_after.saturating_mul(2));
        self.fresh_peers().filter(move |peer| {
            self.peers
                .get(*peer)
                .and_then(|state| state.out_of_silence)
                .is_none_or(|at| now.is_none_or(|now| now.saturating_duration_since(at) >= quiet))
        })
    }

    /// Whether the peer is currently judged silent.
    pub fn is_silent(&self, peer: &OffchainPublicKey) -> bool {
        self.peers.get(peer).is_some_and(|s| s.silent_since.is_some())
    }

    /// The peers currently judged silent.
    pub fn silent_peers(&self) -> impl Iterator<Item = &OffchainPublicKey> {
        self.peers
            .iter()
            .filter_map(|(peer, state)| state.silent_since.is_some().then_some(peer))
    }

    /// Number of peers currently judged silent.
    pub fn silent_count(&self) -> usize {
        self.silent_peers().count()
    }

    /// Number of peers whose state is kept.
    pub fn tracked_peers(&self) -> usize {
        self.peers.len()
    }

    /// Feeds one tick with the cumulative `(peer, total_sent, total_acked)` of the peers and returns what happened.
    /// A peer missing from `totals` is unchanged; totals that decrease become the new baseline and count as no answer.
    pub fn observe(
        &mut self,
        now: Instant,
        totals: impl IntoIterator<Item = (OffchainPublicKey, u64, u64)>,
    ) -> Vec<AckSilenceEvent> {
        let cfg = self.cfg;
        let mut events = Vec::new();

        let interval = self.last_tick.map(|prev| now.saturating_duration_since(prev));
        self.last_tick = Some(now);
        let late = interval.filter(|i| *i > cfg.tick.saturating_mul(LATE_TICK_FACTOR));
        if let Some(interval) = late {
            events.push(AckSilenceEvent::TickLate { interval });
        }
        let late = late.is_some();

        self.peers.values_mut().for_each(|s| s.acked_now = false);
        for (peer, sent, acked) in totals {
            match self.peers.entry(peer) {
                Entry::Vacant(slot) => {
                    // Not a peer that never had traffic, nor one whose unchanged totals the counters keep reporting.
                    if (sent > 0 || acked > 0) && self.dropped.get(&peer) != Some(&(sent, acked)) {
                        let mut state = PeerState::new(now, sent, acked);
                        // Compared with the totals it was dropped with, as `ingest` does against its last ones.
                        let (was_sent, was_acked) = self.dropped.remove(&peer).unwrap_or((0, 0));
                        let (unacked_since, out_of_silence) = self.carried.remove(&peer).unwrap_or_default();
                        state.out_of_silence = out_of_silence;
                        state.unacked_since =
                            unacked_since.or_else(|| (sent > was_sent && acked <= was_acked).then_some(now));
                        slot.insert(state);
                    }
                }
                Entry::Occupied(mut slot) => ingest(&cfg, slot.get_mut(), now, sent, acked),
            }
        }

        let idle = self
            .peers
            .iter()
            .filter(|(peer, s)| {
                !self.retained.contains(*peer) && now.saturating_duration_since(s.last_activity) >= self.idle_retention
            })
            .map(|(peer, _)| *peer)
            .collect::<Vec<_>>();
        for peer in idle {
            if let Some(state) = self.peers.remove(&peer) {
                if let Some(since) = state.silent_since {
                    events.push(AckSilenceEvent::VerdictLapsed {
                        peer,
                        silent_for: now.saturating_duration_since(since),
                        reason: LapseReason::IdleDrop,
                    });
                }
                self.dropped.insert(peer, state.last_totals);
                self.carry(&peer, &state);
            }
        }

        let fresh_window = self.fresh_window();
        let step = interval.unwrap_or_default();
        let fresh = self.peers.values().filter(|s| s.is_fresh(now, fresh_window)).count();

        if late {
            // Nothing was observed during the stall: gaps restart, censored, also after an answer seen now.
            for (peer, state) in self.peers.iter_mut() {
                if state.acked_now {
                    if let Some(since) = state.silent_since.take() {
                        events.push(AckSilenceEvent::AnsweringAgain {
                            peer: *peer,
                            silent_for: now.saturating_duration_since(since),
                        });
                    }
                    state.last_ack = Some(now);
                }
                state.restart_gap(now, true);
            }
            self.blind = self.check_blindness(now, &mut events);
            return events;
        }

        // Answers seen now end their gaps. The last interval is charged if another peer is fresh.
        for (peer, state) in self.peers.iter_mut().filter(|(_, s)| s.acked_now) {
            let others = fresh - 1 > 0;
            let charged = state.charged + if others { step } else { Duration::ZERO };
            if state.armed
                && charged >= GAP_ENDED_MIN
                && let Some(sent_in_gap) = state.loaded(now, cfg.ack_grace, u64::from(cfg.min_unacked))
            {
                events.push(AckSilenceEvent::GapEnded {
                    peer: *peer,
                    gap: charged,
                    wall: now.saturating_duration_since(state.gap_start),
                    sent_in_gap,
                    censored: state.gap_censored,
                    last_ack_age: state.last_ack_age(now),
                });
            }
            if let Some(since) = state.silent_since.take() {
                events.push(AckSilenceEvent::AnsweringAgain {
                    peer: *peer,
                    silent_for: now.saturating_duration_since(since),
                });
            }
            state.last_ack = Some(now);
            state.restart_gap(now, false);
        }

        self.blind = self.check_blindness(now, &mut events);
        if self.blind {
            return events;
        }

        for (peer, state) in self.peers.iter_mut() {
            if !state.armed {
                if state.last_totals.0 <= state.gap_start_sent {
                    continue;
                }
                state.armed = true;
                state.gap_start = now;
            }
            // Only other peers corroborate, and they must be fresh; only corroborated time is charged.
            if fresh - usize::from(state.is_fresh(now, fresh_window)) == 0 {
                continue;
            }
            if state.gap_start < now {
                state.charged += step;
            }
            let gap = state.charged;
            let wall = now.saturating_duration_since(state.gap_start);
            let min = u64::from(cfg.min_unacked);

            let loaded = state.loaded(now, cfg.ack_grace, min);
            while let Some(&threshold) = GAP_THRESHOLDS.get(state.thresholds_crossed) {
                let Some(in_gap) = loaded.filter(|_| gap >= threshold) else {
                    break;
                };
                state.thresholds_crossed += 1;
                events.push(AckSilenceEvent::GapCrossed {
                    peer: *peer,
                    threshold,
                    wall,
                    sent_in_gap: in_gap,
                    censored: state.gap_censored,
                    last_ack_age: state.last_ack_age(now),
                });
            }

            // The condition of a `GapCrossed` at `silence_after`, emitted at the same tick.
            if state.silent_since.is_none()
                && gap >= cfg.silence_after
                && let Some(in_gap) = loaded
            {
                state.silent_since = Some(now);
                events.push(AckSilenceEvent::BecameSilent {
                    peer: *peer,
                    sent_in_gap: in_gap,
                    gap,
                    wall,
                    censored: state.gap_censored,
                    last_ack_age: state.last_ack_age(now),
                });
            }
        }
        events
    }

    /// Ends or starts a blind stretch. When nobody was heard within `silence_after`, every standing verdict lapses and
    /// every gap restarts; returns whether the node is blind.
    fn check_blindness(&mut self, now: Instant, events: &mut Vec<AckSilenceEvent>) -> bool {
        if !self.peers.values().any(|s| s.heard_within(now, self.cfg.silence_after)) {
            if self.heard_anybody && self.blind_since.is_none() {
                self.blind_since = Some(now);
                events.push(AckSilenceEvent::WentBlind);
            }
            for (peer, state) in self.peers.iter_mut() {
                if let Some(since) = state.silent_since.take() {
                    events.push(AckSilenceEvent::VerdictLapsed {
                        peer: *peer,
                        silent_for: now.saturating_duration_since(since),
                        reason: LapseReason::Blind,
                    });
                }
                state.restart_gap(now, true);
            }
            return true;
        }
        self.heard_anybody = true;
        if let Some(since) = self.blind_since.take() {
            events.push(AckSilenceEvent::SeesAgain {
                blind_for: now.saturating_duration_since(since),
            });
        }
        false
    }
}

fn ingest(cfg: &ReturnRelayerSilenceConfig, state: &mut PeerState, now: Instant, sent: u64, acked: u64) {
    // Totals that went down start over: the old samples and gap say nothing about the new counts.
    if sent < state.last_totals.0 || acked < state.last_totals.1 {
        state.last_totals = (sent, acked);
        state.last_activity = now;
        state.acked_now = false;
        state.history = VecDeque::from([Sample { at: now, sent }]);
        state.restart_gap(now, true);
        return;
    }
    if (sent, acked) != state.last_totals {
        state.last_activity = now;
    }
    state.acked_now = acked > state.last_totals.1;
    // An answer ends the stretch in which packets went unacknowledged; if that was a silence, the peer is out of it.
    if state.acked_now {
        if state
            .unacked_since
            .is_some_and(|since| now.saturating_duration_since(since) >= cfg.silence_after)
        {
            state.out_of_silence = Some(now);
        }
        state.unacked_since = None;
    } else if sent > state.last_totals.0 && state.unacked_since.is_none() {
        // Packets went out and nothing came back at this tick. (When something did, the new packets are taken to be
        // answered with it: a peer that is sent and acknowledged in the same tick is not in a silence.)
        state.unacked_since = Some(now);
    }
    // The first tick at or after the arming tick plus half of `silence_after` at which the total rose.
    if state.armed
        && state.late_send.is_none()
        && sent > state.last_totals.0
        && now >= state.gap_start + cfg.silence_after / 2
    {
        state.late_send = Some(now);
    }
    state.last_totals = (sent, acked);

    state.history.push_back(Sample { at: now, sent });
    if let Some(cutoff) = now.checked_sub(cfg.ack_grace) {
        while state.history.get(1).is_some_and(|s| s.at <= cutoff) {
            state.history.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use hopr_api::types::crypto::prelude::{Keypair, OffchainKeypair};

    use super::*;

    const TICK: Duration = Duration::from_millis(250);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Drives a judge with explicit instants: `peers[i]` sends and is acknowledged as told.
    struct Sim {
        judge: AckSilenceJudge,
        start: Instant,
        elapsed: Duration,
        peers: Vec<(OffchainPublicKey, u64, u64)>,
    }

    impl Sim {
        fn new(peers: usize) -> Self {
            Self::with_config(peers, ReturnRelayerSilenceConfig::default())
        }

        fn with_config(peers: usize, cfg: ReturnRelayerSilenceConfig) -> Self {
            Self {
                judge: AckSilenceJudge::new(cfg),
                start: Instant::now(),
                elapsed: Duration::ZERO,
                peers: (0..peers)
                    .map(|_| (*OffchainKeypair::random().public(), 0, 0))
                    .collect(),
            }
        }

        fn peer(&self, i: usize) -> OffchainPublicKey {
            self.peers[i].0
        }

        /// Runs ticks up to and including `until`; peer `i` sends `sends[i]` per tick, all acknowledged when
        /// `acking[i]`.
        fn run(&mut self, until: Duration, sends: &[u64], acking: &[bool]) -> Vec<(Duration, AckSilenceEvent)> {
            let mut events = Vec::new();
            while self.elapsed + TICK <= until {
                self.elapsed += TICK;
                for (i, (_, sent, acked)) in self.peers.iter_mut().enumerate() {
                    *sent += sends[i];
                    if acking[i] {
                        *acked += sends[i].max(1);
                    }
                }
                let now = self.start + self.elapsed;
                for event in self.judge.observe(now, self.peers.clone()) {
                    events.push((self.elapsed, event));
                }
            }
            events
        }
    }

    fn no_verdicts(events: &[(Duration, AckSilenceEvent)]) -> bool {
        !events.iter().any(|(_, e)| {
            matches!(
                e,
                AckSilenceEvent::BecameSilent { .. }
                    | AckSilenceEvent::AnsweringAgain { .. }
                    | AckSilenceEvent::VerdictLapsed { .. }
            )
        })
    }

    fn silent_verdicts(events: &[(Duration, AckSilenceEvent)]) -> Vec<(Duration, &AckSilenceEvent)> {
        events
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::BecameSilent { .. }))
            .map(|(at, e)| (*at, e))
            .collect()
    }

    #[test]
    fn the_fresh_peers_are_those_that_answered_within_the_grace_and_half_a_tick_of_the_last_tick() {
        let cfg = ReturnRelayerSilenceConfig::default();
        let window = cfg.ack_grace + cfg.tick / 2;
        let mut sim = Sim::new(3);
        assert_eq!(0, sim.judge.fresh_peers().count(), "before the first tick");
        // Peers 0 and 1 answer for one second; then peer 0 stops. Peer 2 never has any traffic.
        sim.run(ms(1000), &[10, 10, 0], &[true, true, false]);
        let (a, b) = (sim.peer(0), sim.peer(1));
        assert_eq!(
            HashSet::from([a, b]),
            sim.judge.fresh_peers().copied().collect::<HashSet<_>>()
        );

        // The answers of peer 0 were last seen at 1000 ms: fresh while that is at most `window` old.
        let mut at = ms(1000);
        loop {
            at += TICK;
            sim.run(at, &[10, 10, 0], &[false, true, false]);
            let age = at - ms(1000);
            let is_fresh = sim.judge.fresh_peers().any(|p| *p == a);
            assert_eq!(age <= window, is_fresh, "at age {age:?}, window {window:?}");
            assert!(sim.judge.fresh_peers().any(|p| *p == b));
            assert_eq!(1 + usize::from(is_fresh), sim.judge.fresh_peers().count());
            if !is_fresh {
                break;
            }
        }
    }

    #[test]
    fn a_peer_that_stops_acking_is_judged_after_the_silence_and_not_before() {
        let mut sim = Sim::new(2);
        let events = sim.run(ms(10_000), &[10, 10], &[false, true]);
        let (a, b) = (sim.peer(0), sim.peer(1));

        // Baseline at 250 ms, the gap arms at 500 ms and reaches 2 s of charged time at 2500 ms.
        assert_eq!(
            silent_verdicts(&events),
            vec![(
                ms(2500),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    // 10 per 250 ms tick: 80 sent by 2000 ms, 20 by 500 ms.
                    sent_in_gap: 70,
                    gap: ms(2000),
                    wall: ms(2000),
                    // The gap began at the first sight of the peer.
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
        assert!(sim.judge.is_silent(&a));
        assert!(!sim.judge.is_silent(&b));
        assert_eq!(sim.judge.silent_peers().copied().collect::<Vec<_>>(), vec![a]);
    }

    #[test]
    fn fewer_than_the_minimum_packets_judge_nobody() {
        let mut sim = Sim::new(2);
        // A trickle of 8 packets in all, then none: never loaded.
        let mut events = sim.run(ms(2000), &[1, 10], &[false, true]);
        events.extend(sim.run(ms(20_000), &[0, 10], &[false, true]));
        assert!(silent_verdicts(&events).is_empty());
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, AckSilenceEvent::GapCrossed { .. } | AckSilenceEvent::GapEnded { .. })),
            "an unloaded gap must emit nothing"
        );
    }

    #[test]
    fn an_unloaded_gap_that_ends_with_an_ack_emits_nothing() {
        // A sends one packet per tick for 2 s (8 in all) and then answers: armed and long enough to be reported, but
        // never loaded.
        let mut sim = Sim::new(2);
        sim.run(ms(2000), &[1, 10], &[false, true]);
        sim.peers[0].2 += 1;
        let events = sim.run(ms(2250), &[0, 10], &[false, true]);
        assert!(events.is_empty(), "{events:?}");

        // Control: with 3 per tick the gap is loaded (18 sent, at least 500 ms old) and ends with 1750 ms charged.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(2000), &[3, 10], &[false, true]);
        sim.peers[0].2 += 1;
        let events = sim.run(ms(2250), &[0, 10], &[false, true]);
        assert_eq!(
            events,
            vec![(
                ms(2250),
                AckSilenceEvent::GapEnded {
                    peer: a,
                    gap: ms(1750),
                    wall: ms(1750),
                    sent_in_gap: 18,
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
    }

    #[test]
    fn exactly_the_minimum_packets_judge() {
        // 2 per tick, armed at 500 ms: at 2.5 s (2 s charged) the packets up to 2 s count (grace 500 ms), 14; each
        // 250 ms tick after adds 2.
        for (min_unacked, at) in [(14, ms(2500)), (15, ms(2750)), (16, ms(2750)), (17, ms(3000))] {
            let cfg = ReturnRelayerSilenceConfig {
                min_unacked,
                ..Default::default()
            };
            let mut sim = Sim::with_config(2, cfg);
            let events = sim.run(ms(4000), &[2, 10], &[false, true]);
            let verdicts = silent_verdicts(&events);
            assert_eq!(1, verdicts.len(), "min {min_unacked}");
            assert_eq!(at, verdicts[0].0, "min {min_unacked}");
        }
    }

    /// A peer that gets few packets is judged on the few: the load is counted in the gap, not in a window of the last
    /// `silence_after`.
    #[test]
    fn a_peer_that_gets_few_packets_is_judged_when_the_gap_holds_enough() {
        // 4 per second: judged once the 16th packet is past the grace, not at 2 s.
        let mut sim = Sim::new(2);
        let events = sim.run(ms(8000), &[1, 10], &[false, true]);
        let verdicts = silent_verdicts(&events);
        assert_eq!(1, verdicts.len());
        assert_eq!(ms(4750), verdicts[0].0, "the 16th packet counts once it is 500 ms old");
    }

    /// With `silence_after` at 2 s the verdict is the `GapCrossed` at 2000 ms: the same tick, the same peer.
    #[test]
    fn the_verdict_and_the_gap_crossing_at_silence_after_come_at_the_same_tick() {
        let mut sim = Sim::new(2);
        let (a, events) = (sim.peer(0), sim.run(ms(6000), &[10, 10], &[false, true]));
        let at = |wanted: &dyn Fn(&AckSilenceEvent) -> bool| {
            events
                .iter()
                .filter(|(_, e)| wanted(e))
                .map(|(t, _)| *t)
                .collect::<Vec<_>>()
        };
        let crossed = at(
            &|e| matches!(e, AckSilenceEvent::GapCrossed { peer, threshold, .. } if *peer == a && *threshold == ms(2000)),
        );
        let judged = at(&|e| matches!(e, AckSilenceEvent::BecameSilent { peer, .. } if *peer == a));
        assert_eq!(1, crossed.len());
        assert_eq!(crossed, judged);
    }

    #[test]
    fn packets_sent_within_the_grace_do_not_count() {
        let mut sim = Sim::new(2);
        // One packet at 250 ms (the baseline) and one at 500 ms, which arms the gap.
        sim.run(ms(500), &[1, 10], &[false, true]);
        // Quiet to 2250 ms (2 s charged at 2500 ms), then one burst at 2500 ms.
        sim.run(ms(2250), &[0, 10], &[false, true]);
        let at_burst = sim.run(ms(2500), &[100, 10], &[false, true]);
        let at_2750 = sim.run(ms(2750), &[0, 10], &[false, true]);
        assert!(silent_verdicts(&at_burst).is_empty());
        assert!(
            silent_verdicts(&at_2750).is_empty(),
            "the burst is still inside the grace, so the window holds nothing"
        );

        // At 3000 ms the burst is 500 ms old and counts: 100 of it and the one packet that armed the gap.
        let events = sim.run(ms(3000), &[0, 10], &[false, true]);
        assert!(matches!(
            silent_verdicts(&events).as_slice(),
            [(_, AckSilenceEvent::BecameSilent { sent_in_gap: 101, .. })]
        ));
    }

    #[test]
    fn nobody_is_judged_without_corroboration() {
        let mut sim = Sim::new(2);
        let events = sim.run(ms(20_000), &[10, 10], &[false, false]);
        assert!(events.is_empty(), "{events:?}");

        let mut lone = Sim::new(1);
        let events = lone.run(ms(20_000), &[10], &[false]);
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_peer_acknowledging_alone_is_not_its_own_corroboration() {
        let mut sim = Sim::new(1);
        let mut events = Vec::new();
        // One ack every 1.5 s: gaps of 1.5 s, each past the 1 s threshold, but nobody else is heard.
        for round in 1..=10 {
            events.extend(sim.run(ms(1500 * round), &[10], &[false]));
            sim.peers[0].2 += 1;
        }
        assert!(
            !events.iter().any(|(_, e)| matches!(
                e,
                AckSilenceEvent::BecameSilent { .. } | AckSilenceEvent::GapCrossed { .. }
            )),
            "{events:?}"
        );
    }

    #[test]
    fn a_global_pause_judges_nobody_even_when_peers_resume_one_after_the_other() {
        let mut sim = Sim::new(3);
        let mut events = sim.run(ms(3000), &[10, 10, 10], &[true, true, true]);
        // The last acks are staggered: C's at 3 s, B's at 3.25 s and A's at 3.5 s.
        events.extend(sim.run(ms(3250), &[10, 10, 10], &[true, true, false]));
        events.extend(sim.run(ms(3500), &[10, 10, 10], &[true, false, false]));
        // Nobody acks for 10 s, though traffic keeps flowing.
        events.extend(sim.run(ms(13_000), &[10, 10, 10], &[false, false, false]));
        // Everybody resumes together.
        events.extend(sim.run(ms(15_000), &[10, 10, 10], &[true, true, true]));
        assert!(no_verdicts(&events), "{events:?}");

        // A second pause, ended by the peers answering at 25.25 s, 26 s and 26.75 s.
        events.extend(sim.run(ms(25_000), &[10, 10, 10], &[false, false, false]));
        events.extend(sim.run(ms(25_750), &[10, 10, 10], &[true, false, false]));
        events.extend(sim.run(ms(26_500), &[10, 10, 10], &[true, true, false]));
        events.extend(sim.run(ms(30_000), &[10, 10, 10], &[true, true, true]));
        assert!(no_verdicts(&events), "{events:?}");
    }

    #[test]
    fn acks_that_trickle_never_produce_a_verdict() {
        let mut sim = Sim::new(2);
        let mut events = Vec::new();
        // One ack of A every T/2 (every fourth tick), B steady.
        for round in 0..40 {
            let until = ms(1000 * (round + 1));
            events.extend(sim.run(until - ms(750), &[10, 10], &[false, true]));
            events.extend(sim.run(until, &[10, 10], &[false, true]));
            sim.peers[0].2 += 1;
        }
        assert!(silent_verdicts(&events).is_empty(), "{events:?}");
    }

    #[test]
    fn the_verdict_lifts_with_the_next_ack_and_a_second_silence_is_judged_again() {
        let mut sim = Sim::new(2);
        let first = sim.run(ms(4000), &[10, 10], &[false, true]);
        let a = sim.peer(0);
        assert_eq!(silent_verdicts(&first).len(), 1);
        assert!(sim.judge.is_silent(&a));

        // A answers once at 4250 ms; the verdict dates from 2500 ms.
        sim.peers[0].2 += 1;
        let answered = sim.run(ms(4250), &[10, 10], &[false, true]);
        assert!(answered.contains(&(
            ms(4250),
            AckSilenceEvent::AnsweringAgain {
                peer: a,
                silent_for: ms(1750)
            }
        )));
        assert!(!sim.judge.is_silent(&a));
        assert_eq!(sim.judge.silent_count(), 0);

        // It stops again: the gap arms at 4500 ms and the verdict comes 2 s later.
        let second = sim.run(ms(8000), &[10, 10], &[false, true]);
        let verdicts = silent_verdicts(&second);
        assert_eq!(verdicts.len(), 1, "{second:?}");
        assert_eq!(verdicts[0].0, ms(6500));
        assert!(sim.judge.is_silent(&a));
    }

    #[test]
    fn gap_events_fire_once_per_threshold_and_per_gap() {
        let mut sim = Sim::new(2);
        let events = sim.run(ms(12_000), &[10, 10], &[false, true]);
        let a = sim.peer(0);

        let crossed = events
            .iter()
            .filter_map(|(at, e)| match e {
                AckSilenceEvent::GapCrossed {
                    peer,
                    threshold,
                    sent_in_gap,
                    censored,
                    ..
                } if *peer == a => Some((*at, *threshold, *sent_in_gap, *censored)),
                _ => None,
            })
            .collect::<Vec<_>>();
        // Baseline at 250 ms, armed at 500 ms. A threshold is crossed once the charged time reaches it and the gap is
        // loaded: `late_send` is 1500 ms (the arming tick plus T / 2 = 1 s), so the gap is loaded from 2000 ms. The 1 s
        // threshold (charged time reached at 1500 ms) is crossed at 2000 ms; the others are later anyway.
        assert_eq!(
            crossed,
            vec![
                (ms(2000), ms(1000), 50, true),
                (ms(2500), ms(2000), 70, true),
                (ms(3500), ms(3000), 110, true),
                (ms(5500), ms(5000), 190, true),
                (ms(10_500), ms(10_000), 390, true),
            ]
        );

        sim.peers[0].2 += 1;
        let ended = sim.run(ms(12_250), &[10, 10], &[false, true]);
        let ends = ended
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::GapEnded { .. }))
            .collect::<Vec<_>>();
        assert_eq!(
            ends,
            vec![&(
                ms(12_250),
                AckSilenceEvent::GapEnded {
                    peer: a,
                    gap: ms(11_750),
                    wall: ms(11_750),
                    // 10 per tick, 500 ms before 12250 ms: 470 sent, 10 of them before the gap.
                    sent_in_gap: 460,
                    // It began at the first sight of the peer, which never answered before.
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );

        // The next gap counts afresh.
        let next = sim.run(ms(14_000), &[10, 10], &[false, true]);
        let first = next
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::GapCrossed { threshold, .. } if *threshold == ms(1000)))
            .collect::<Vec<_>>();
        // It began at an observed ack, so it is not censored.
        assert_eq!(
            first,
            vec![&(
                // Armed at 12.5 s, `late_send` at 13.5 s, loaded from 14 s.
                ms(14_000),
                AckSilenceEvent::GapCrossed {
                    peer: a,
                    threshold: ms(1000),
                    wall: ms(1500),
                    // 540 sent by 13.5 s, 490 at the restart.
                    sent_in_gap: 50,
                    censored: false,
                    // The ack that ended the previous gap, 1750 ms ago.
                    last_ack_age: Some(ms(1750)),
                }
            )]
        );
    }

    #[test]
    fn state_of_idle_peers_is_dropped() {
        let mut sim = Sim::new(2);
        sim.run(ms(250), &[1, 1], &[false, true]);
        // From here only B has traffic.
        sim.run(ms(59_750), &[0, 10], &[false, true]);
        assert_eq!(sim.judge.tracked_peers(), 2);
        sim.run(ms(60_250), &[0, 10], &[false, true]);
        assert_eq!(sim.judge.tracked_peers(), 1);
        assert!(!sim.judge.is_silent(&sim.peer(0)));

        // Its totals stay unchanged and the counters keep reporting them: it must not come back.
        for until in [60_500, 61_000, 90_000, 200_000] {
            sim.run(ms(until), &[0, 10], &[false, true]);
            assert_eq!(sim.judge.tracked_peers(), 1, "re-inserted by {until} ms");
        }

        // It is tracked afresh as soon as its totals change.
        let events = sim.run(ms(200_250), &[1, 10], &[false, true]);
        assert_eq!(sim.judge.tracked_peers(), 2);
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_verdict_lapses_when_its_peer_is_dropped_as_idle() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        let events = sim.run(ms(3000), &[10, 10], &[false, true]);
        assert_eq!(silent_verdicts(&events).len(), 1);
        // A's traffic stops at 3 s; it is dropped 60 s later. Its verdict dates from 2500 ms.
        let events = sim.run(ms(70_000), &[0, 10], &[false, true]);
        let lapsed = events
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::VerdictLapsed { .. }))
            .collect::<Vec<_>>();
        assert_eq!(
            lapsed,
            vec![&(
                ms(63_000),
                AckSilenceEvent::VerdictLapsed {
                    peer: a,
                    silent_for: ms(60_500),
                    reason: LapseReason::IdleDrop,
                }
            )]
        );
        assert_eq!(sim.judge.silent_count(), 0);
        assert_eq!(sim.judge.tracked_peers(), 1);
    }

    #[test]
    fn peers_without_traffic_are_not_tracked() {
        let mut sim = Sim::new(3);
        sim.run(ms(5000), &[0, 0, 0], &[false, false, false]);
        assert_eq!(sim.judge.tracked_peers(), 0);
    }

    #[test]
    fn a_peer_first_seen_mid_stream_and_odd_totals_do_not_panic() {
        let mut judge = AckSilenceJudge::new(ReturnRelayerSilenceConfig::default());
        let start = Instant::now();
        let a = *OffchainKeypair::random().public();
        let b = *OffchainKeypair::random().public();

        judge.observe(start, [(a, 1_000_000, 999_000), (b, u64::MAX - 1, u64::MAX - 1)]);
        // Totals that go backwards, saturate, or stall.
        judge.observe(start + ms(250), [(a, 5, 3), (b, u64::MAX, u64::MAX)]);
        judge.observe(start + ms(500), [(a, u64::MAX, 0), (b, 0, 0)]);
        // An instant before the one already seen.
        judge.observe(start, [(a, 1, 1)]);
        judge.observe(start + ms(60_000), []);
        assert!(judge.silent_count() <= 2);
    }

    #[test]
    fn a_peer_first_seen_mid_stream_is_judged_only_on_what_it_was_seen_doing() {
        let mut sim = Sim::new(2);
        sim.peers[0].1 = 5_000_000;
        sim.peers[1].1 = 7_000_000;
        sim.peers[1].2 = 6_999_000;
        let events = sim.run(ms(2500), &[10, 10], &[false, true]);
        assert!(matches!(
            silent_verdicts(&events).as_slice(),
            [(_, AckSilenceEvent::BecameSilent { sent_in_gap: 70, .. })]
        ));
    }

    #[test]
    fn a_blind_tick_has_no_fresh_peers_and_no_witnesses_whatever_the_fresh_window() {
        // The fresh window (1.75 s + half of the 1 s tick) reaches `silence_after`, so an answer 2 s old is fresh but
        // blind.
        let cfg = ReturnRelayerSilenceConfig {
            tick: Duration::from_secs(1),
            ack_grace: Duration::from_millis(1750),
            silence_after: Duration::from_secs(2),
            ..Default::default()
        };
        let mut sim = Sim::with_config(2, cfg);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        assert_eq!(2, sim.judge.fresh_peers().count());
        let events = sim.run(ms(3000), &[10, 10], &[false, false]);
        assert!(
            events
                .iter()
                .any(|(at, e)| *at == ms(3000) && matches!(e, AckSilenceEvent::WentBlind))
        );
        assert_eq!(0, sim.judge.fresh_peers().count());
        assert_eq!(0, sim.judge.witnesses().count());
    }

    #[test]
    fn a_late_tick_that_ends_a_blind_stretch_has_fresh_peers() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        sim.run(ms(3500), &[10, 10], &[false, false]);
        assert_eq!(0, sim.judge.fresh_peers().count(), "blind");
        // One second after the last tick: late, and peer 0 answers.
        sim.peers[0].2 += 10;
        let events = sim.judge.observe(sim.start + ms(4500), sim.peers.clone());
        assert!(events.iter().any(|e| matches!(e, AckSilenceEvent::TickLate { .. })));
        assert!(sim.judge.fresh_peers().any(|p| *p == a));
    }

    #[test]
    fn a_late_blind_tick_has_no_fresh_peers_whatever_the_fresh_window() {
        let cfg = ReturnRelayerSilenceConfig {
            tick: ms(100),
            ack_grace: Duration::from_secs(1),
            silence_after: ms(1040),
            ..Default::default()
        };
        let mut sim = Sim::with_config(2, cfg);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        // A single late tick, 1.04 s later: nobody was heard within `silence_after`, but both answers are within
        // the 1.05 s fresh window.
        let events = sim.judge.observe(sim.start + ms(2040), sim.peers.clone());
        assert!(events.iter().any(|e| matches!(e, AckSilenceEvent::TickLate { .. })));
        assert!(events.iter().any(|e| matches!(e, AckSilenceEvent::WentBlind)));
        assert_eq!(0, sim.judge.fresh_peers().count());
    }

    #[test]
    fn a_peer_first_seen_with_its_packets_unanswered_is_no_witness_for_two_silence_afters_after_a_late_answer() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[0, 10], &[false, true]);
        // First sent to at 1.25 s, nothing more after it; its first answer comes at 3.75 s.
        sim.run(ms(1250), &[20, 10], &[false, true]);
        sim.run(ms(3500), &[0, 10], &[false, true]);
        sim.run(ms(3750), &[0, 10], &[true, true]);
        assert!(sim.judge.fresh_peers().any(|p| *p == a));
        assert!(!sim.judge.witnesses().any(|p| *p == a));
        sim.run(ms(7500), &[0, 10], &[true, true]);
        assert!(!sim.judge.witnesses().any(|p| *p == a));
        sim.run(ms(7750), &[0, 10], &[true, true]);
        assert!(sim.judge.witnesses().any(|p| *p == a));

        // Control: answered at once, it is no silence.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[0, 10], &[false, true]);
        sim.run(ms(1250), &[20, 10], &[false, true]);
        sim.run(ms(1500), &[0, 10], &[true, true]);
        assert!(sim.judge.witnesses().any(|p| *p == a));
    }

    #[test]
    fn a_peer_tracked_again_after_an_idle_drop_is_judged_against_the_totals_it_was_dropped_with() {
        // Unanswered packets after the drop start the stretch; with the baseline at zero they would not.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        sim.run(ms(62_000), &[0, 10], &[false, true]);
        assert_eq!(1, sim.judge.tracked_peers(), "peer 0 was dropped as idle");
        sim.run(ms(62_250), &[20, 10], &[false, true]);
        sim.run(ms(64_500), &[0, 10], &[false, true]);
        sim.run(ms(64_750), &[0, 10], &[true, true]);
        assert!(sim.judge.fresh_peers().any(|p| *p == a));
        assert!(!sim.judge.witnesses().any(|p| *p == a));
    }

    #[test]
    fn a_peer_tracked_again_with_sent_and_acked_both_up_starts_no_stretch() {
        // It has old losses (sent above acked), but this answer came with the new packets.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(250), &[10, 10], &[false, true]);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        sim.run(ms(62_000), &[0, 10], &[false, true]);
        assert_eq!(1, sim.judge.tracked_peers(), "peer 0 was dropped as idle");
        sim.run(ms(62_250), &[20, 10], &[true, true]);
        sim.run(ms(64_500), &[0, 10], &[false, true]);
        sim.run(ms(64_750), &[0, 10], &[true, true]);
        assert!(sim.judge.witnesses().any(|p| *p == a));
    }

    #[test]
    fn the_onset_of_an_uplink_outage_judges_nobody() {
        let mut sim = Sim::new(2);
        let (a, b) = (sim.peer(0), sim.peer(1));
        // 10 per tick to each. B's last ack is seen at 9.75 s and A's at 10 s, then the uplink drops: sends are
        // counted, nothing is heard.
        let mut events = sim.run(ms(9750), &[10, 10], &[true, true]);
        events.extend(sim.run(ms(10_000), &[10, 10], &[true, false]));
        let outage = sim.run(ms(20_000), &[10, 10], &[false, false]);
        // At 12 s B's gap is 2 s, its window holds 60 sends and A was heard 2 s ago: stale.
        assert!(outage.iter().all(|(_, e)| !matches!(
            e,
            AckSilenceEvent::BecameSilent { .. } | AckSilenceEvent::GapCrossed { .. }
        )));
        events.extend(outage);
        assert!(no_verdicts(&events), "{events:?}");
        assert_eq!(sim.judge.silent_count(), 0);
        let _ = (a, b);
    }

    #[test]
    fn a_dead_peer_is_judged_again_after_a_global_outage() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        // A never answers; B does until 10 s.
        let first = sim.run(ms(10_000), &[10, 10], &[false, true]);
        assert_eq!(silent_verdicts(&first).len(), 1);
        assert!(sim.judge.is_silent(&a));

        // The uplink is down for 5 s: at 12 s nobody has been heard for T, the verdict lapses, every gap restarts.
        let outage = sim.run(ms(15_000), &[10, 10], &[false, false]);
        assert_eq!(
            outage
                .iter()
                .filter(|(_, e)| !matches!(e, AckSilenceEvent::GapCrossed { .. }))
                .map(|(at, e)| (*at, e))
                .collect::<Vec<_>>(),
            vec![
                (ms(12_000), &AckSilenceEvent::WentBlind),
                (
                    ms(12_000),
                    &AckSilenceEvent::VerdictLapsed {
                        peer: a,
                        // The verdict dates from 2500 ms.
                        silent_for: ms(9500),
                        reason: LapseReason::Blind,
                    }
                )
            ]
        );
        assert!(!sim.judge.is_silent(&a));

        // B resumes at 15.25 s, A does not: A is judged afresh after T of corroborated silence, counted from the
        // arming tick of its restarted gap (15.25 s).
        let after = sim.run(ms(20_000), &[10, 10], &[false, true]);
        assert_eq!(
            silent_verdicts(&after),
            vec![(
                ms(17_250),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    sent_in_gap: 70,
                    gap: ms(2000),
                    wall: ms(2000),
                    // The gap restarted at a blind tick, and A never answered.
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
        assert!(sim.judge.is_silent(&a));
        // The restarted gap is censored.
        assert!(after.iter().any(|(at, e)| *at == ms(16_750)
            && matches!(e, AckSilenceEvent::GapCrossed { peer, censored: true, .. } if *peer == a)));
    }

    #[test]
    fn an_outage_longer_than_t_is_reported_as_one_blind_stretch() {
        let mut sim = Sim::new(2);
        let mut events = sim.run(ms(10_000), &[10, 10], &[true, true]);
        // Nobody answers from 10.25 s to 15 s: the node is blind from 12 s (2 s after the last ack).
        events.extend(sim.run(ms(15_000), &[10, 10], &[false, false]));
        // Both resume at 15.25 s.
        events.extend(sim.run(ms(20_000), &[10, 10], &[true, true]));
        let blindness = events
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::WentBlind | AckSilenceEvent::SeesAgain { .. }))
            .collect::<Vec<_>>();
        assert_eq!(
            blindness,
            vec![
                &(ms(12_000), AckSilenceEvent::WentBlind),
                &(ms(15_250), AckSilenceEvent::SeesAgain { blind_for: ms(3250) }),
            ]
        );
        assert!(no_verdicts(&events), "{events:?}");
    }

    #[test]
    fn a_peer_that_lags_after_an_outage_is_judged_with_a_censored_verdict() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(10_000), &[10, 10], &[true, true]);
        sim.run(ms(15_000), &[10, 10], &[false, false]);
        // B answers again from 15.25 s, A does not.
        let events = sim.run(ms(20_000), &[10, 10], &[false, true]);
        assert_eq!(
            silent_verdicts(&events),
            vec![(
                ms(17_250),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    sent_in_gap: 70,
                    gap: ms(2000),
                    wall: ms(2000),
                    censored: true,
                    // A's last ack was seen at 10 s: the verdict does not look like a clean silence.
                    last_ack_age: Some(ms(7250)),
                }
            )]
        );
    }

    #[test]
    fn idle_time_is_not_charged() {
        // X's last ack is seen at 1 s; nothing is sent to X until a burst of 20 at 10 s, acked at 10.75 s; the others
        // answer all along.
        let mut sim = Sim::new(2);
        let x = sim.peer(0);
        let mut events = sim.run(ms(1000), &[10, 10], &[true, true]);
        events.extend(sim.run(ms(9750), &[0, 10], &[false, true]));
        events.extend(sim.run(ms(10_000), &[20, 10], &[false, true]));
        events.extend(sim.run(ms(10_500), &[0, 10], &[false, true]));
        // Nothing so far: no verdict, no crossing, no report.
        assert!(events.is_empty(), "{events:?}");
        assert!(!sim.judge.is_silent(&x));
        // The gap armed at 10 s; only the time since then is charged (500 ms at 10.5 s), not the 9 s of idleness.
        assert_eq!(Some(ms(500)), sim.judge.charged(&x));

        // The burst is isolated, so its gap is never loaded: the answers at 10.75 s end it without a report.
        let ended = sim.run(ms(10_750), &[0, 10], &[true, true]);
        assert!(ended.is_empty(), "{ended:?}");
    }

    #[test]
    fn a_long_unanswered_burst_after_idle_is_judged_from_its_first_send() {
        let mut sim = Sim::new(2);
        let x = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[true, true]);
        sim.run(ms(9750), &[0, 10], &[false, true]);
        // The burst of 20 per tick at 10 s is never answered: armed at 10 s, 2 s charged at 12 s.
        let events = sim.run(ms(12_500), &[20, 10], &[false, true]);
        let verdicts = silent_verdicts(&events);
        assert_eq!(
            verdicts,
            vec![(
                ms(12_000),
                &AckSilenceEvent::BecameSilent {
                    peer: x,
                    // 20 per tick from 10 s to 11.5 s, those at least the grace old at 12 s: all of the burst, not a
                    // window of the last 2 s.
                    sent_in_gap: 140,
                    gap: ms(2000),
                    wall: ms(2000),
                    censored: false,
                    last_ack_age: Some(ms(11_000)),
                }
            )]
        );
    }

    #[test]
    fn a_late_tick_restarts_the_gaps_and_judges_nothing() {
        let mut sim = Sim::new(2);
        let (a, b) = (sim.peer(0), sim.peer(1));
        // A is 1.5 s into a loaded gap, and has crossed 1 s (at 2 s, when the gap became loaded).
        let before = sim.run(ms(2000), &[10, 10], &[false, true]);
        assert!(before.iter().any(|(_, e)| matches!(
            e,
            AckSilenceEvent::GapCrossed { peer, threshold, .. } if *peer == a && *threshold == ms(1000)
        )));

        // The task stalls for 3.75 s: the next tick comes at 5.75 s.
        sim.elapsed += ms(3500);
        let late = sim.run(ms(5750), &[10, 10], &[false, true]);
        assert_eq!(late, vec![(ms(5750), AckSilenceEvent::TickLate { interval: ms(3750) })]);
        assert!(!sim.judge.is_silent(&a));

        // The gap started over at the late tick, armed at 6 s, and is censored.
        let next = sim.run(ms(8000), &[10, 10], &[false, true]);
        let crossed = next
            .iter()
            .filter(|(_, e)| matches!(e, AckSilenceEvent::GapCrossed { .. }))
            .map(|(at, e)| (*at, e))
            .collect::<Vec<_>>();
        assert_eq!(
            crossed,
            vec![
                (
                    // Armed at 6 s, `late_send` at 7 s, loaded from 7.5 s.
                    ms(7500),
                    &AckSilenceEvent::GapCrossed {
                        peer: a,
                        threshold: ms(1000),
                        wall: ms(1500),
                        sent_in_gap: 50,
                        censored: true,
                        last_ack_age: None,
                    }
                ),
                (
                    ms(8000),
                    &AckSilenceEvent::GapCrossed {
                        peer: a,
                        threshold: ms(2000),
                        wall: ms(2000),
                        sent_in_gap: 70,
                        censored: true,
                        last_ack_age: None,
                    }
                )
            ]
        );
        assert_eq!(silent_verdicts(&next).len(), 1);
        assert_eq!(silent_verdicts(&next)[0].0, ms(8000));
        let _ = b;
    }

    #[test]
    fn a_late_tick_that_sees_an_answer_lifts_a_verdict_without_a_gap_report() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(3000), &[10, 10], &[false, true]);
        assert!(sim.judge.is_silent(&a));
        sim.elapsed += ms(3750);
        sim.peers[0].2 += 1;
        let events = sim.run(ms(7000), &[10, 10], &[false, true]);
        assert_eq!(
            events,
            vec![
                (ms(7000), AckSilenceEvent::TickLate { interval: ms(4000) }),
                (
                    ms(7000),
                    AckSilenceEvent::AnsweringAgain {
                        peer: a,
                        // The verdict dates from 2500 ms.
                        silent_for: ms(4500)
                    }
                )
            ]
        );
    }

    #[test]
    fn a_run_of_late_ticks_in_which_nobody_answers_lapses_the_verdicts() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(3000), &[10, 10], &[false, true]); // verdict on A at 2.5 s; B last heard at 3 s
        assert!(sim.judge.is_silent(&a));
        let mut events = Vec::new();
        for until in [4000, 5000, 6000] {
            sim.elapsed += ms(750); // each tick 1 s after the previous one: late
            events.extend(sim.run(ms(until), &[10, 10], &[false, false]));
        }
        // At 5 s nobody has been heard for T.
        assert_eq!(
            events
                .iter()
                .filter(|(at, _)| *at == ms(5000))
                .map(|(_, e)| e)
                .collect::<Vec<_>>(),
            vec![
                &AckSilenceEvent::TickLate { interval: ms(1000) },
                &AckSilenceEvent::WentBlind,
                &AckSilenceEvent::VerdictLapsed {
                    peer: a,
                    silent_for: ms(2500),
                    reason: LapseReason::Blind
                },
            ]
        );
        assert!(!sim.judge.is_silent(&a));
        assert!(silent_verdicts(&events).is_empty());

        // B answers at the next late tick: the node sees again.
        sim.elapsed += ms(750);
        let back = sim.run(ms(7000), &[10, 10], &[false, true]);
        assert_eq!(
            back,
            vec![
                (ms(7000), AckSilenceEvent::TickLate { interval: ms(1000) }),
                (ms(7000), AckSilenceEvent::SeesAgain { blind_for: ms(2000) }),
            ]
        );
    }

    #[test]
    fn totals_that_start_over_are_a_new_baseline() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(2250), &[10, 10], &[false, true]); // A has 1.75 s charged; its verdict is due at 2.5 s
        sim.peers[0].1 = 0; // A's counters start over: 10 at 2.5 s
        let events = sim.run(ms(5000), &[10, 10], &[false, true]);
        // Re-armed at 2.75 s from the new baseline, judged T later.
        assert_eq!(
            silent_verdicts(&events),
            vec![(
                ms(4750),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    sent_in_gap: 70,
                    gap: ms(2000),
                    wall: ms(2000),
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
    }

    #[test]
    fn an_answer_after_a_stale_spell_corroborates_the_one_interval_it_arrived_in() {
        // A never answers; B answers until 1 s. A's gap arms at 500 ms and is charged while B is fresh
        // (age <= 625 ms): up to 1.5 s, 1 s in all.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        sim.run(ms(2000), &[10, 10], &[false, false]);
        assert_eq!(Some(ms(1000)), sim.judge.charged(&a));
        // B, stale since 1.75 s, answers at 2.25 s: (2 s, 2.25 s] is charged, not the time since B went stale.
        sim.run(ms(2250), &[10, 10], &[false, true]);
        assert_eq!(Some(ms(1250)), sim.judge.charged(&a));

        // The longest interval that is not late (3 ticks, 1.75 s to 2.5 s) is charged whole.
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        sim.run(ms(1750), &[10, 10], &[false, false]);
        sim.elapsed += ms(500);
        let events = sim.run(ms(2500), &[10, 10], &[false, true]);
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, AckSilenceEvent::TickLate { .. }))
        );
        assert_eq!(Some(ms(1750)), sim.judge.charged(&a));
    }

    #[test]
    fn ordinary_jitter_is_not_a_late_tick() {
        let mut judge = AckSilenceJudge::new(ReturnRelayerSilenceConfig::default());
        let start = Instant::now();
        let a = *OffchainKeypair::random().public();
        let b = *OffchainKeypair::random().public();
        let (mut at, mut sent, mut acked) = (start, 0, 0);
        // Intervals of 1 to 3 ticks; exactly 3 ticks is not more than 3 ticks.
        for step in [250, 500, 250, 750, 400, 250, 600, 750, 250] {
            at += ms(step);
            sent += 10;
            acked += 10;
            let events = judge.observe(at, [(a, sent, 0), (b, sent, acked)]);
            assert!(
                !events.iter().any(|e| matches!(e, AckSilenceEvent::TickLate { .. })),
                "{step} ms: {events:?}"
            );
        }
        let events = judge.observe(at + ms(751), [(a, sent, 0), (b, sent, acked)]);
        assert_eq!(events, vec![AckSilenceEvent::TickLate { interval: ms(751) }]);
    }

    /// The gap-crossing events of `peer` as `(at, threshold, wall, censored)`.
    fn crossings(
        events: &[(Duration, AckSilenceEvent)],
        peer: OffchainPublicKey,
    ) -> Vec<(Duration, Duration, Duration, bool)> {
        events
            .iter()
            .filter_map(|(at, e)| match e {
                AckSilenceEvent::GapCrossed {
                    peer: p,
                    threshold,
                    wall,
                    censored,
                    ..
                } if *p == peer => Some((*at, *threshold, *wall, *censored)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_short_outage_with_staggered_resumption_judges_nobody() {
        let mut sim = Sim::new(2);
        let (a, b) = (sim.peer(0), sim.peer(1));
        // Both last acks are seen at 10 s, then the uplink drops. Sends keep being counted.
        let mut events = sim.run(ms(10_000), &[10, 10], &[true, true]);
        // From 10.75 s to 11.5 s nobody is fresh (ages above 625 ms) and nobody is blind (the last ack is less than T
        // old).
        events.extend(sim.run(ms(11_750), &[10, 10], &[false, false]));
        // A's first ack is seen at 12 s. B's gap armed at 10.25 s and was charged at 10.5 s (A's age 500 ms) and at
        // 12 s (A's age 0): 500 ms, well below T.
        events.extend(sim.run(ms(12_000), &[10, 10], &[true, false]));
        assert!(no_verdicts(&events), "{events:?}");
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, AckSilenceEvent::GapCrossed { .. }))
        );
        // B resumes at 12.25 s: its gap ends with 750 ms charged and 2 s of wall time.
        let ended = sim.run(ms(12_250), &[10, 10], &[true, true]);
        assert_eq!(
            ended,
            vec![(
                ms(12_250),
                AckSilenceEvent::GapEnded {
                    peer: b,
                    gap: ms(750),
                    wall: ms(2000),
                    // 490 sent by 12.25 s, 470 by 11.75 s, 400 at the start of the gap.
                    sent_in_gap: 70,
                    censored: false,
                    // B's previous ack was seen at 10 s.
                    last_ack_age: Some(ms(2250)),
                }
            )]
        );
        let later = sim.run(ms(15_000), &[10, 10], &[true, true]);
        assert!(later.is_empty(), "{later:?}");
        assert_eq!(sim.judge.silent_count(), 0);
        let _ = a;
    }

    #[test]
    fn a_staggered_onset_charges_only_corroborated_time() {
        let mut sim = Sim::new(3);
        let (a, b, c) = (sim.peer(0), sim.peer(1), sim.peer(2));
        // Last acks: C at 9.5 s, B at 9.75 s, A at 10.25 s (a gap arms one tick after its ack), then the uplink drops.
        let mut events = sim.run(ms(9500), &[10, 10, 10], &[true, true, true]);
        events.extend(sim.run(ms(9750), &[10, 10, 10], &[true, true, false]));
        events.extend(sim.run(ms(10_250), &[10, 10, 10], &[true, false, false]));
        events.extend(sim.run(ms(10_750), &[10, 10, 10], &[false, false, false]));
        assert_eq!(
            [ms(0), ms(750), ms(1000)],
            [a, b, c].map(|peer| sim.judge.charged(&peer).unwrap_or_default()),
            "the charged times at 10.75 s"
        );
        events.extend(sim.run(ms(20_000), &[10, 10, 10], &[false, false, false]));
        // Fresh means an ack at most 625 ms ago, so ages 0, 250 and 500 ms at these ticks.
        // C (armed at 9.75 s) is charged 250 ms at each tick from 10 s to 10.75 s (A fresh): 1 s at 10.75 s; after that
        //   nobody is fresh.
        // B (armed at 10 s): charged at 10.25 s, 10.5 s, 10.75 s (A fresh): 750 ms, nothing.
        // A (armed at 10.5 s): nobody else is fresh at 10.5 s (B, C aged 750 ms and more): nothing.
        // At 12.25 s the node is blind and every gap restarts.
        //
        // C reaches 1 s at 10.75 s, but its gap is loaded only from 11.25 s (`late_send` 10.75 s plus the grace),
        // when nobody is fresh any more: nothing is crossed. The charged times pin the accounting.
        assert!(crossings(&events, a).is_empty() && crossings(&events, b).is_empty());
        assert!(crossings(&events, c).is_empty());
        assert!(no_verdicts(&events), "{events:?}");
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events.contains(&(ms(12_250), AckSilenceEvent::WentBlind)), "{events:?}");
    }

    #[test]
    fn a_dead_peer_next_to_a_steady_one_is_judged_at_exactly_t() {
        let mut sim = Sim::new(2);
        let events = sim.run(ms(10_000), &[10, 10], &[false, true]);
        let a = sim.peer(0);
        // Gap and wall coincide when somebody is always fresh.
        assert_eq!(
            silent_verdicts(&events),
            vec![(
                ms(2500),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    sent_in_gap: 70,
                    gap: ms(2000),
                    wall: ms(2000),
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
    }

    /// A is dead; B acknowledges once every `period`, the first ack seen at `period + 250 ms`.
    fn verdicts_next_to_a_slow_corroborator(period: Duration) -> (Vec<(Duration, AckSilenceEvent)>, Sim) {
        let mut sim = Sim::new(2);
        let mut events = Vec::new();
        for round in 1..=60 {
            events.extend(sim.run(period * round, &[10, 10], &[false, false]));
            sim.peers[1].2 += 1;
        }
        (events, sim)
    }

    #[test]
    fn a_dead_peer_next_to_a_corroborator_acking_every_second_is_judged_at_3_5_s() {
        let (events, sim) = verdicts_next_to_a_slow_corroborator(ms(1000));
        let a = sim.peer(0);
        // B's acks are seen at 1.25 s, 2.25 s, ...; before the first nobody is heard (blind, gaps restart at every
        // tick up to 1 s). A's gap arms at 1.25 s. B is fresh at ages 0, 250 and 500 ms, stale at 750 ms: 750 ms are
        // charged per second, except in the first: 1.5 and 1.75 s (500 ms), 2.25 to 2.75 s (1.25 s), 3.25 s (1.5 s),
        // 3.5 s (1.75 s) and 3.75 s (2 s).
        assert_eq!(
            silent_verdicts(&events),
            vec![(
                ms(3750),
                &AckSilenceEvent::BecameSilent {
                    peer: a,
                    sent_in_gap: 90,
                    gap: ms(2000),
                    wall: ms(2500),
                    censored: true,
                    last_ack_age: None,
                }
            )]
        );
    }

    #[test]
    fn a_dead_peer_next_to_a_corroborator_acking_every_three_seconds_is_never_judged() {
        let (events, sim) = verdicts_next_to_a_slow_corroborator(ms(3000));
        // B is fresh for 750 ms of every 3 s, and the node is blind (nobody heard for T) from 2 s
        // after each ack, which restarts every gap: A never has more than 750 ms charged.
        assert!(silent_verdicts(&events).is_empty(), "{events:?}");
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, AckSilenceEvent::GapCrossed { .. }))
        );
        assert_eq!(sim.judge.silent_count(), 0);
    }

    /// Ticks 260 ms apart; A acknowledges every `period` ticks from tick 1, D never. Returns the tick at which D's
    /// charged time first reaches 1 s. With `silence_after` at 1 s that is the tick of its verdict: the gap is loaded
    /// by then, so the verdict tells the charged time.
    fn tick_of_the_first_second(period: usize) -> Option<usize> {
        let mut judge = AckSilenceJudge::new(ReturnRelayerSilenceConfig {
            silence_after: ms(1000),
            ..Default::default()
        });
        let start = Instant::now();
        let a = *OffchainKeypair::random().public();
        let d = *OffchainKeypair::random().public();
        let (mut sent, mut acked) = (0, 0);
        for tick in 0..30usize {
            sent += 10;
            if tick >= 1 && (tick - 1) % period == 0 {
                acked += 1;
            }
            let events = judge.observe(start + ms(260) * tick as u32, [(a, sent, acked), (d, sent, 0)]);
            if events
                .iter()
                .any(|e| matches!(e, AckSilenceEvent::BecameSilent { peer, .. } if *peer == d))
            {
                return Some(tick);
            }
        }
        None
    }

    #[test]
    fn freshness_tolerates_half_a_tick_of_jitter() {
        // The window is 625 ms. A acked two ticks ago (520 ms) is fresh, so with an ack every third tick D (armed at
        // tick 1) is charged from tick 2: 1.04 s at tick 5.
        assert_eq!(tick_of_the_first_second(3), Some(5));
        // Acked three ticks ago (780 ms) is stale: with an ack every fourth tick, tick 4 is not charged and 1 s is
        // reached at tick 6.
        assert_eq!(tick_of_the_first_second(4), Some(6));
    }

    /// Feeds the ticks `(at_ms, x_sent, x_acked, y_sent, y_acked)` to a fresh judge and returns the
    /// events of the last one; all earlier ones must be empty.
    fn events_at_the_last_tick(ticks: &[(u64, u64, u64, u64, u64)]) -> (OffchainPublicKey, Vec<AckSilenceEvent>) {
        let mut judge = AckSilenceJudge::new(ReturnRelayerSilenceConfig::default());
        let start = Instant::now();
        let x = *OffchainKeypair::random().public();
        let y = *OffchainKeypair::random().public();
        let mut last = Vec::new();
        for (i, &(at, xs, xa, ys, ya)) in ticks.iter().enumerate() {
            last = judge.observe(start + ms(at), [(x, xs, xa), (y, ys, ya)]);
            if i + 1 < ticks.len() {
                assert!(last.is_empty(), "{at} ms: {last:?}");
            }
        }
        (x, last)
    }

    #[test]
    fn a_gap_ended_report_needs_500_ms_of_charged_time_and_a_loaded_gap() {
        // Both ack at 250 ms; X arms at 500 ms (40 sent, 20 at the restart) while Y answers there. Y is fresh at 750 ms
        // and at the third tick, stale after that, so X is charged only until then. X keeps being sent to and answers
        // at 2000 ms: its gap is 1500 ms long, loaded (`late_send` at 1500 ms; 100 sent by then, 20 at the
        // restart).
        let ticks = |third: u64| {
            [
                (0, 10, 0, 10, 0),
                (250, 20, 1, 20, 1),
                (500, 40, 1, 40, 2),
                (750, 60, 1, 60, 2),
                (third, 80, 1, 80, 2),
                (1250, 100, 1, 100, 2),
                (1500, 120, 1, 120, 2),
                (1750, 140, 1, 140, 2),
                (2000, 160, 2, 160, 2),
            ]
        };
        // 250 ms + 250 ms charged: exactly the minimum.
        let (x, events) = events_at_the_last_tick(&ticks(1000));
        assert_eq!(
            events,
            vec![AckSilenceEvent::GapEnded {
                peer: x,
                gap: ms(500),
                wall: ms(1500),
                sent_in_gap: 100,
                censored: false,
                last_ack_age: Some(ms(1750)),
            }]
        );
        // 250 ms + 249 ms charged: just below it.
        let (_, events) = events_at_the_last_tick(&ticks(999));
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn freshness_ends_exactly_at_the_grace_plus_half_a_tick() {
        // Y's last ack is seen at 500 ms, X's gap arms at that tick. At the next tick Y is `age` old: fresh up to 625
        // ms (grace 500 ms plus half of 250 ms), stale after. X is sent to at 1500 ms and answers at 2000 ms,
        // when Y is stale in both cases; what X was charged shows in its report.
        let ticks = |age: u64| {
            [
                (0, 10, 0, 10, 0),
                (250, 20, 1, 20, 1),
                (500, 40, 1, 40, 2),
                (500 + age, 60, 1, 60, 2),
                (1500, 80, 1, 80, 2),
                (2000, 100, 2, 100, 2),
            ]
        };
        let (x, events) = events_at_the_last_tick(&ticks(625));
        assert_eq!(
            events,
            vec![AckSilenceEvent::GapEnded {
                peer: x,
                gap: ms(625),
                wall: ms(1500),
                sent_in_gap: 60,
                censored: false,
                last_ack_age: Some(ms(1750)),
            }]
        );
        // One millisecond more and Y is stale: nothing was charged.
        let (_, events) = events_at_the_last_tick(&ticks(626));
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn an_answer_seen_at_a_late_tick_restarts_its_gap_censored() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        // The task stalls, and A's ack is first seen at the late tick at 5 s.
        sim.elapsed += ms(3750);
        sim.peers[0].2 += 1;
        let events = sim.run(ms(7500), &[10, 10], &[false, true]);
        // The gap armed at 5.25 s.
        assert_eq!(
            crossings(&events, a),
            vec![
                (ms(6750), ms(1000), ms(1500), true),
                (ms(7250), ms(2000), ms(2000), true)
            ]
        );
    }

    #[test]
    fn answered_now_tells_whether_the_peer_was_heard_at_the_last_tick_verdict_or_not() {
        let mut sim = Sim::new(2);
        let (a, b) = (sim.peer(0), sim.peer(1));
        sim.run(ms(1000), &[10, 10], &[false, true]);
        assert!(!sim.judge.answered_now(&a) && sim.judge.answered_now(&b));
        // No verdict stands on B and none on A at 1 s; A answers at the next tick.
        sim.run(ms(1250), &[10, 10], &[true, true]);
        assert!(sim.judge.answered_now(&a));
        sim.run(ms(1500), &[10, 10], &[false, true]);
        assert!(!sim.judge.answered_now(&a), "an answer is of one tick");
        assert!(
            !sim.judge.answered_now(&OffchainKeypair::random().public().to_owned()),
            "unknown peers did not answer"
        );

        // After a verdict, on the tick of the answer.
        sim.run(ms(5000), &[10, 10], &[false, true]);
        assert!(sim.judge.is_silent(&a));
        sim.run(ms(5250), &[10, 10], &[true, true]);
        assert!(sim.judge.answered_now(&a) && !sim.judge.is_silent(&a));
    }

    #[test]
    fn answered_now_holds_on_a_late_tick() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        // One long interval, 4 s, in which A answered.
        sim.elapsed += ms(3750);
        sim.peers[0].2 += 5;
        sim.peers[1].2 += 5;
        let now = sim.start + sim.elapsed + TICK;
        sim.elapsed += TICK;
        let events = sim.judge.observe(now, sim.peers.clone());
        assert!(events.iter().any(|e| matches!(e, AckSilenceEvent::TickLate { .. })));
        assert!(sim.judge.answered_now(&a));
    }

    /// A peer the judge dropped as idle is tracked afresh when its totals change, and what its totals already
    /// hold at that first sight is no answer: an answer in the same tick as the packet it answers goes unseen.
    #[test]
    fn a_dropped_peer_tracked_afresh_does_not_show_an_answer_in_the_tick_it_reappears() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        sim.run(ms(70_000), &[0, 0], &[false, false]);
        assert_eq!(0, sim.judge.tracked_peers(), "dropped as idle");
        // One packet and its acknowledgment arrive inside one tick.
        sim.run(ms(70_250), &[1, 0], &[true, false]);
        assert_eq!(1, sim.judge.tracked_peers());
        assert!(!sim.judge.answered_now(&a));
    }

    /// A retained peer is not dropped as idle, so the same answer is seen at the tick it arrives.
    #[test]
    fn a_retained_peer_is_not_dropped_as_idle_and_its_answer_is_seen() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(1000), &[10, 10], &[false, true]);
        sim.judge.retain_peers([a]);
        sim.run(ms(70_000), &[0, 0], &[false, false]);
        assert_eq!(1, sim.judge.tracked_peers(), "only the retained peer is kept");
        sim.run(ms(70_250), &[1, 0], &[true, false]);
        assert!(sim.judge.answered_now(&a));
        // Released, it is dropped like any other once it has been idle long enough.
        sim.judge.retain_peers([]);
        sim.run(ms(140_000), &[0, 0], &[false, false]);
        assert_eq!(0, sim.judge.tracked_peers());
    }

    #[test]
    fn a_lapse_carries_its_reason() {
        // Blind: nobody is heard.
        let mut sim = Sim::new(2);
        let events = sim.run(ms(3000), &[10, 10], &[false, true]);
        assert_eq!(1, silent_verdicts(&events).len());
        let events = sim.run(ms(8000), &[0, 0], &[false, false]);
        assert!(events.iter().any(|(_, e)| matches!(
            e,
            AckSilenceEvent::VerdictLapsed {
                reason: LapseReason::Blind,
                ..
            }
        )));
    }

    #[test]
    fn a_forgotten_peer_that_just_left_a_silence_is_no_witness_when_tracked_again() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(2750), &[10, 10], &[false, true]);
        sim.run(ms(3000), &[0, 10], &[true, true]);
        assert!(!sim.judge.witnesses().any(|p| *p == a));
        sim.judge.forget(&a);
        sim.run(ms(3500), &[0, 10], &[true, true]);
        assert!(sim.judge.fresh_peers().any(|p| *p == a));
        assert!(
            !sim.judge.witnesses().any(|p| *p == a),
            "twice `silence_after` after its answer"
        );
        sim.run(ms(7000), &[0, 10], &[true, true]);
        assert!(sim.judge.witnesses().any(|p| *p == a));
    }

    #[test]
    fn a_peer_dropped_as_idle_carries_no_end_of_silence() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        sim.run(ms(2750), &[10, 10], &[false, true]);
        sim.run(ms(3000), &[0, 10], &[true, true]);
        sim.run(ms(70_000), &[0, 10], &[false, true]);
        assert_eq!(1, sim.judge.tracked_peers(), "peer 0 was dropped as idle");
        assert!(!sim.judge.carried.contains_key(&a));
    }

    #[test]
    fn forgetting_a_peer_drops_its_verdict_without_an_event_and_judges_it_afresh() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        let events = sim.run(ms(3000), &[10, 10], &[false, true]);
        assert_eq!(1, silent_verdicts(&events).len());
        sim.judge.forget(&a);
        assert!(!sim.judge.is_silent(&a));
        // Its unchanged totals do not bring it back; traffic that goes unanswered does, and is judged afresh.
        let events = sim.run(ms(3250), &[0, 10], &[false, true]);
        assert!(no_verdicts(&events));
        let events = sim.run(ms(7000), &[10, 10], &[false, true]);
        assert_eq!(1, silent_verdicts(&events).len());
    }

    /// What A's events at which ticks were, by kind and time: `(ms, kind)`.
    fn kinds_of(events: &[(Duration, AckSilenceEvent)], peer: OffchainPublicKey) -> Vec<(u64, String)> {
        events
            .iter()
            .filter_map(|(at, e)| {
                let (p, kind) = match e {
                    AckSilenceEvent::GapCrossed { peer, threshold, .. } => {
                        (peer, format!("crossed {}", threshold.as_millis()))
                    }
                    AckSilenceEvent::GapEnded { peer, .. } => (peer, "ended".to_string()),
                    AckSilenceEvent::BecameSilent { peer, .. } => (peer, "silent".to_string()),
                    AckSilenceEvent::AnsweringAgain { peer, .. } => (peer, "answering".to_string()),
                    _ => return None,
                };
                (*p == peer).then_some((at.as_millis() as u64, kind))
            })
            .collect()
    }

    /// Sustained traffic, at any rate: the gap arms at 500 ms, `late_send` is 1500 ms and the gap is loaded from 2000
    /// ms, so the crossing of 1 s is at 2 s and the verdict, with 2 s charged, at 2.5 s.
    #[test]
    fn sustained_traffic_loads_the_gap_one_grace_after_late_send_at_any_rate() {
        for (sends, min_unacked) in [(10, 16), (1, 1)] {
            let cfg = ReturnRelayerSilenceConfig {
                min_unacked,
                ..Default::default()
            };
            let mut sim = Sim::with_config(2, cfg);
            let a = sim.peer(0);
            let events = sim.run(ms(4000), &[sends, 10], &[false, true]);
            assert_eq!(
                vec![
                    (2000, "crossed 1000".to_string()),
                    (2500, "crossed 2000".to_string()),
                    (2500, "silent".to_string()),
                    (3500, "crossed 3000".to_string())
                ],
                kinds_of(&events, a),
                "{sends} per tick"
            );
        }
    }

    /// A burst and then nothing is no evidence of a dead peer, however large: not judged, not crossed, and no report
    /// when its acks arrive late.
    #[test]
    fn an_isolated_burst_is_never_judged_and_its_late_acks_end_no_gap() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        let mut events = sim.run(ms(250), &[1, 10], &[false, true]);
        // The burst of 20 arms the gap at 500 ms.
        events.extend(sim.run(ms(500), &[20, 10], &[false, true]));
        events.extend(sim.run(ms(3250), &[0, 10], &[false, true]));
        // Its acks arrive 3 s after the arming.
        sim.peers[0].2 += 21;
        events.extend(sim.run(ms(10_000), &[0, 10], &[false, true]));
        assert!(kinds_of(&events, a).is_empty(), "{events:?}");
        assert_eq!(0, sim.judge.silent_count());
    }

    /// An isolated burst, silence, and a second burst 5 s after the arming to a peer that stays dead: `late_send` is
    /// 5.5 s and the gap is loaded from 6.0 s, with 5.5 s charged: every threshold up to 5 s is crossed at that tick,
    /// together with the verdict.
    #[test]
    fn a_second_burst_in_the_second_half_of_the_gap_loads_it_at_once() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        let mut events = sim.run(ms(250), &[1, 10], &[false, true]);
        events.extend(sim.run(ms(500), &[20, 10], &[false, true]));
        events.extend(sim.run(ms(5250), &[0, 10], &[false, true]));
        assert!(kinds_of(&events, a).is_empty());
        events.extend(sim.run(ms(5500), &[20, 10], &[false, true]));
        events.extend(sim.run(ms(7000), &[0, 10], &[false, true]));
        assert_eq!(
            vec![
                (6000, "crossed 1000".to_string()),
                (6000, "crossed 2000".to_string()),
                (6000, "crossed 3000".to_string()),
                (6000, "crossed 5000".to_string()),
                (6000, "silent".to_string()),
            ],
            kinds_of(&events, a)
        );
        let verdict = silent_verdicts(&events);
        assert!(matches!(
            verdict[0].1,
            AckSilenceEvent::BecameSilent { sent_in_gap: 40, gap, .. } if *gap == ms(5500)
        ));
    }

    /// The residual false positive: a healthy peer whose acks lag 2.5 s behind a burst that is followed by one more
    /// packet 1 s into the gap looks dead. The burst at 500 ms arms the gap, the packet at 1500 ms is `late_send`; the
    /// gap is loaded from 2.0 s, the verdict comes at 2.5 s and the acks at 3.0 s end the gap and the verdict
    /// (`silent_for` 500 ms).
    #[test]
    fn a_burst_and_one_late_packet_with_acks_lagging_2_5_s_is_judged_for_half_a_second() {
        let mut sim = Sim::new(2);
        let a = sim.peer(0);
        let mut events = sim.run(ms(250), &[1, 10], &[false, true]);
        events.extend(sim.run(ms(500), &[20, 10], &[false, true]));
        events.extend(sim.run(ms(1250), &[0, 10], &[false, true]));
        events.extend(sim.run(ms(1500), &[1, 10], &[false, true]));
        events.extend(sim.run(ms(2750), &[0, 10], &[false, true]));
        sim.peers[0].2 += 22;
        events.extend(sim.run(ms(3500), &[0, 10], &[false, true]));
        assert_eq!(
            vec![
                (2000, "crossed 1000".to_string()),
                (2500, "crossed 2000".to_string()),
                (2500, "silent".to_string()),
                (3000, "ended".to_string()),
                (3000, "answering".to_string()),
            ],
            kinds_of(&events, a)
        );
        let answering = events
            .iter()
            .find_map(|(_, e)| match e {
                AckSilenceEvent::AnsweringAgain { silent_for, .. } => Some(*silent_for),
                _ => None,
            })
            .expect("the verdict is lifted");
        assert_eq!(ms(500), answering, "the verdict stood for half a second");
        assert_eq!(0, sim.judge.silent_count());
    }

    #[test]
    fn the_log_target_is_the_module_path() {
        // The one filter operators set: RUST_LOG=hopr_transport::protocol::ack_silence=debug.
        assert_eq!(
            module_path!().strip_suffix("::tests"),
            Some("hopr_transport::protocol::ack_silence")
        );
        assert_eq!(LOG_TARGET, module_path!().strip_suffix("::tests").unwrap());
    }
}
