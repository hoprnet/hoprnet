//! Acting on the verdicts of the ack silence judge at the replying node.
//!
//! A relayer judged silent is *set aside* as the first hop of return paths: the SURB store drops the SURBs
//! it holds through it and stops spending them (see `SurbStore::set_aside_relayer`), and the Sessions
//! those SURBs belonged to are told they are gone.
//!
//! # The hold
//!
//! At the verdict the Exit stops *using* the relayer's SURBs but keeps them: the first pass, and the repeats before
//! `hold` (10 s by default; 0 switches the hold off, and the first pass purges as it used to) has passed since the
//! confirmation, are *hold* passes (`SurbStore::hold_relayer_aside`). The SURBs through the relayer move to the
//! ring's held set and stay in the level the Session reports, counted nowhere: a level report is an estimate that
//! only ever loses SURBs (produced minus consumed minus evicted), so what is kept must not be booked. A relayer that
//! was only slow and is a witness again within the hold (see below) is taken back (`SurbStore::unsilence_relayer`),
//! and its SURBs return to the places their arrival gives them: nothing was lost. The SURBs older than what is left at
//! the head of the ring come up first, a run as long as what the tiers spent during the hold, which is why a relayer is
//! not taken back at its first answer (the run goes through a relayer that is answering again). When the hold
//! runs out and the relayer is still set aside, `SetAsideAction::GiveUp` runs a *refuse* pass: the held SURBs, and
//! what arrived since, are dropped and booked, once, and the passes after it refuse (a ring that appears or becomes
//! corroborated later is purged directly; one that stayed held because nobody vouched for it at the give-up is given up
//! when it is). The rule of the guard below applies to every pass.
//!
//! The log has one line per event: `return relayer held aside`, `return relayer taken back` (with `held_for_ms`),
//! `return relayer given up`, and, with the hold off, `return relayer set aside`.
//!
//! # The common-mode guard
//!
//! Purging a relayer's SURBs only helps when healthy SURBs remain to be spent instead. When every first relayer of a
//! stock is silent (an outage that all of them share), the purge gains nothing and costs the stock the Exit needs
//! when the path returns. So a relayer is set aside in a ring only when another first return relayer of the same
//! stock, a *witness*, is answering. The store checks it per ring, in the one pass that also does the purge, against
//! the key ids of the peers `AckSilenceStep::answering_peers` names: the judge's witnesses
//! (`AckSilenceJudge::witnesses`: fresh, and not just out of a silence of their own, so that a relayer that has only
//! just come back does not get the others purged at the end of a common outage), less the peers set aside or
//! waiting. The refusal is a mark of the ring, not of the node: a ring that is not corroborated keeps and uses the
//! relayer's SURBs while others refuse them.
//!
//! A relayer the store does not set aside in any ring for want of a witness is *waiting*, and is treated as any
//! set-aside the store has not confirmed: nothing is refused, no probe ping goes out, no eviction is booked and no
//! reinstatement follows. The store is asked again after 1 s, then after 2 s, 4 s and so on up to 30 s, and at the
//! next step when a peer becomes a witness that was none at any earlier attempt of the episode (at most once a second;
//! not for a relayer with no SURB at all, which only the timer asks again), for as long as the verdict stands. An
//! answer, a lapsed verdict or `set_aside_max` (after which the peer is dropped and judged afresh) end the waiting. The
//! waiting is counted and logged once at info per episode, if there is stock that is not corroborated; a relayer with
//! no SURB at all is only logged at debug.
//!
//! Once a ring is marked the relayer is confirmed, and the pass is repeated every `REFRESH_EVERY` (and at the same
//! new-witness trigger), while somebody answers: it marks and purges the rings that have become corroborated since (a
//! Session opened later, a ring whose other relayer came back) and books what it purged like the first pass. It never
//! clears a mark (a witness must be fresh at the tick, and a healthy relayer that is sent few packets is fresh only
//! part of the time): marks go with `unsilence_relayer`, at the relayer's reinstatement. Probing, reinstatement, the
//! cooldown and `set_aside_max` do not depend on it.
//!
//! The mark follows the store's pass instead of preceding the pool's queue, as it did before the guard: a relayer
//! that is not corroborated must not be refused, not even for a moment. What it costs is that the refusal starts
//! after the pool's queue delay plus one pass; SURBs through the relayer that come up meanwhile are spent, as they
//! were before the verdict.
//!
//! A set-aside ends in exactly two ways: the judge counts the peer as a witness again
//! (`AckSilenceJudge::witnesses`: fresh, and out of its silence for `2 * silence_after`), or it expires after
//! `set_aside_max` (doubled by every expiry the peer lets pass without answering, up to eight times, so that a peer
//! that is gone for good costs ever fewer purge cycles).
//! Nothing else the judge says about it counts. In particular a lapsed verdict (the node went blind, as an idle
//! node does every few seconds, or the judge dropped the peer as idle) says nothing about the peer, and
//! reinstating on it would send the next burst of replies through a dead relayer again, to purge them again.
//!
//! The first answer of a relayer after a silence does not end it: it says only that the relayer delivered something
//! sent that long ago, and a link that delays every datagram answers late for as long as it delays, so that taking the
//! relayer back at once sends every reply into it. (The answer only makes the probes fast, for as long as the judge
//! needs.) An unconfirmed peer (waiting for corroboration or for a key id) is still dropped at its first answer.
//!
//! A set-aside relayer gets no SURB traffic, so it could never be seen answering again. It is pinged instead:
//! the policy asks for a `Probe` when one is due, and a ping is an ordinary zero-hop
//! packet to the peer as next hop, which spends no SURB and carries no Session data. The peer's
//! acknowledgment of it is what the judge sees as an answer (`AckSilenceJudge::answered_now`); the ping's own
//! result is only logged. The judge does not drop a set-aside peer as idle
//! (`AckSilenceJudge::retain_peers`), so that no answer goes unseen.
//!
//! Operational facts. A relayer whose link was cut and is back stays set aside until its answers have made it a
//! witness: `2 * silence_after` after the last late one, for which the probes go every second. After the give-up that
//! is also when its ring stops refusing it (the ring keeps naming it to the end of its notice window); the SURBs
//! through it that reach the head of a ring meanwhile are discarded, and the share a SURB carries with them. A hold
//! that ends by the expiry of `set_aside_max` (the hold is always shorter) or whose ring stayed held because no other
//! relayer of its stock answered at the give-up returns its SURBs to service although the relayer never answered; the
//! second is given up by the first pass that finds a witness. The clocks of a set-aside (the probe schedule and its
//! lifetime) start when the store is told to refuse the relayer, which can be later than the verdict if its key id
//! cannot be resolved yet; a set-aside that is never confirmed is dropped after `set_aside_max`.
//!
//! A ring that is evicted and rebuilt for the same pseudonym, or that is folded into an admitted ring between the two
//! halves of a pass (the quarantine pass and the admitted pass), is unmarked until the next pass, at most
//! `REFRESH_EVERY` away (sooner on a new witness): the SURBs through the relayer are used there meanwhile.
//!
//! The pass runs on the blocking pool behind a `catch_unwind`. The guard only has an effect where panics unwind:
//! the workspace sets `panic = "abort"` for the `dev`, `candidate` and `release` profiles, so in a node a panic in the
//! pass aborts the process, and since all state is in memory nothing stale survives the restart. The guard is kept,
//! at no cost, for the profiles that do unwind (the test profile); a pass that panicked is asked for again at the
//! next step.
//!
//! The pieces are kept apart so that each can be tested alone: `SetAsidePolicy` is pure and turns judge
//! events into `SetAsideAction`s with the time passed in, `AckSilenceStep` is the judge and the policy
//! driven together one tick at a time, and `apply_actions` does the only I/O, on a store and two lookups
//! it is handed.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use futures::channel::mpsc::Receiver;
use hopr_api::{
    chain::HoprKeyIdent,
    types::{crypto::types::OffchainPublicKey, internal::prelude::HoprPseudonym},
};
use hopr_protocol_hopr::{ReturnedSurbs, SetAsideOutcome, SetAsideStance, SurbStore};
use hopr_transport_probe::ping::{HeartbeatSendPingTx, PingQueryReplier, PingQueryResult};

use super::ack_silence::{AckSilenceEvent, AckSilenceJudge, LOG_TARGET};
use crate::config::ReturnRelayerSilenceConfig;

/// Why a set-aside relayer was taken back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub enum ReinstateReason {
    /// It was seen to answer.
    Answered,
    /// It was set aside for `set_aside_max` without answering.
    Expired,
}

/// What the policy asks the node to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetAsideAction {
    /// Stop spending SURBs through the peer and drop the ones held.
    SetAside(OffchainPublicKey),
    /// Spend SURBs through the peer again.
    Reinstate {
        peer: OffchainPublicKey,
        reason: ReinstateReason,
        /// How long the peer was set aside.
        set_aside_for: Duration,
    },
    /// A set-aside that the store was never told about ended without being in force: the policy has dropped it, and
    /// nothing is to be done but to have the judge judge the peer afresh. (No store call, no reinstatement.)
    Dropped(OffchainPublicKey),
    /// The pass of the store is due again for a peer it refuses ([`SetAsidePolicy::refresh_due`]: every
    /// [`REFRESH_EVERY`] while it stays set aside, and when a new witness appears): rings that became corroborated
    /// since are marked and purged. Asked again at every step
    /// until the caller has done it ([`SetAsidePolicy::refreshed`]). Probes, reinstatement, the cooldown and
    /// `set_aside_max` do not depend on it.
    Refresh(OffchainPublicKey),
    /// The hold of the peer's SURBs is over ([`SetAsidePolicy::give_up_due`]): run a refuse pass, which drops what the
    /// rings hold aside for it and what arrived since, and book it. From then on the passes for the peer refuse.
    /// Asked again at every step until the caller has done it ([`SetAsidePolicy::gave_up`]).
    GiveUp(OffchainPublicKey),
    /// A probe of the set-aside peer is due: send it a ping, and tell the policy it went
    /// ([`SetAsidePolicy::probe_sent`]). Asked again at every step until it has.
    Probe(OffchainPublicKey),
    /// The peer was judged silent inside the cooldown of its last reinstatement, with the hold off, and is left alone
    /// for now. Informative: nothing is to be done.
    SilentInsideCooldown(OffchainPublicKey),
}

/// Turns judge events into [`SetAsideAction`]s and holds the cooldown and the probe schedule. Pure: no I/O,
/// time comes in.
///
/// * `BecameSilent` sets the peer aside, unless the hold is off (`hold` zero, where a set-aside purges at the verdict)
///   and it was reinstated because it answered less than `cooldown` ago. A peer that proved alive and goes silent again
///   that soon is then deferred, and set aside at the first step after the cooldown if the judge still holds it silent
///   then, without a new `BecameSilent`, which the judge emits only once per verdict. A deferral ends with the verdict:
///   an answer or a lapse drops it. With a hold the cooldown defers nothing: the verdict purges nothing, the peer is
///   held, probed every second, taken back by the witness rule or given up at the end of the hold, inside the cooldown
///   as outside it.
/// * A *confirmed* set-aside peer (the store refuses or holds its SURBs) is reinstated when the judge counts it as a
///   witness again (`is_witness`: fresh, and not out of a silence of at least `silence_after` within the last `2 *
///   silence_after`), which starts the cooldown; or when it has been set aside for `set_aside_max`, which does not. Its
///   first answer does not reinstate it: a first answer after a silence says only that the relayer delivered something
///   sent that long ago (answers that were in flight during the silence), and spending its SURBs at once sends every
///   reply into the link that is still delivering late. The rule waits out those answers; it does not measure how old
///   an answer is. An *unconfirmed* peer (waiting for corroboration or a key id) is dropped at its first answer. Only a
///   reinstatement starts a cooldown: an answer from a peer that was merely deferred must not push the end of its
///   cooldown out, or a relayer that answers once in a while would never be set aside.
/// * `VerdictLapsed` changes nothing for a set-aside peer, it stays set aside and keeps being probed.
/// * A set-aside peer is probed: while it is held (the hold is on and not given up) the first probe is due
///   [`FAST_PROBE_EVERY`] after it was set aside and every [`FAST_PROBE_EVERY`] after; likewise for `2 * silence_after`
///   plus a second after any answer of a confirmed peer, so that it can be fresh when the judge would count it as a
///   witness; otherwise the first probe is due `probe_backoff_initial` after it was set aside, and every probe sent
///   doubles the wait up to `probe_backoff_max` (fast probes leave the back-off where it was). A probe counts as sent
///   once the ping request is queued in the node's ping channel (neither the ping nor its result is waited for). One
///   the caller could not queue leaves the schedule alone and is asked again at the next step. Probes are due only once
///   the store refuses the peer. The schedule is dropped with the peer's reinstatement, and a later set-aside starts a
///   fresh one.
/// * A set-aside whose lifetime (`set_aside_max`, doubled by every expiry without an answer up to eight times, reset by
///   an answer) is over ends without a cooldown. The doubling of a peer that is not set aside again within twice the
///   lifetime that followed is forgotten.
#[derive(Debug)]
pub struct SetAsidePolicy {
    cooldown: Duration,
    probe_backoff_initial: Duration,
    probe_backoff_max: Duration,
    set_aside_max: Duration,
    /// How long the SURBs of a set-aside peer are held before they are given up; zero: they are given up at once.
    hold: Duration,
    /// How long after its last late answer the judge keeps a peer from being a witness: `2 * silence_after`.
    quiet: Duration,
    /// Peers set aside.
    set_aside: HashMap<OffchainPublicKey, SetAside>,
    /// Peers whose last set-aside expired without an answer, and what the next lasts. Forgotten once the peer was
    /// not set aside again within twice that lifetime after the expiry.
    escalation: HashMap<OffchainPublicKey, Escalation>,
    /// When peers were last reinstated by an answer; kept for `cooldown`. Read only with the hold off.
    answered: HashMap<OffchainPublicKey, Instant>,
    /// Peers judged silent inside their cooldown, waiting for it to end.
    deferred: HashSet<OffchainPublicKey>,
}

/// What the policy keeps of a peer that is set aside.
#[derive(Debug, Clone, Copy)]
struct SetAside {
    /// When the policy set the peer aside.
    since: Instant,
    /// When the store was told to refuse the peer's SURBs ([`SetAsidePolicy::silenced`]). Until then the
    /// action is asked for again at every step: the peer may have had no key id yet. The lifetime and the probe
    /// schedule run from here, not from `since`: a set-aside is not in force before the store refuses the peer.
    confirmed_at: Option<Instant>,
    /// How long this set-aside lasts without an answer, from `confirmed_at`.
    lifetime: Duration,
    /// When the next probe is due; meaningful once confirmed.
    next_probe: Instant,
    /// The wait after the next probe that is sent.
    backoff: Duration,
    /// When the store is asked again, while the peer is waiting for corroboration (see
    /// [`SetAsidePolicy::uncorroborated`]); until then no action is asked for. Otherwise the action is asked for at
    /// every step until the store has refused the peer.
    retry_at: Instant,
    /// The wait after the next retry.
    retry_backoff: Duration,
    /// Whether the store answered that no other first relayer of the stock is answering: the peer is *waiting*.
    waiting: bool,
    /// When the pass of the store is due again once the peer is confirmed.
    next_refresh: Instant,
    /// The hold is over and the store was told to give the peer's SURBs up.
    given_up: bool,
    /// Until when probes go out every [`FAST_PROBE_EVERY`]: after an answer of the peer, for the time it takes the
    /// judge to count it as a witness again.
    fast_until: Option<Instant>,
}

impl SetAside {
    fn new(now: Instant, probe_backoff_initial: Duration, lifetime: Duration) -> Self {
        Self {
            since: now,
            confirmed_at: None,
            lifetime,
            next_probe: now,
            backoff: probe_backoff_initial,
            retry_at: now,
            retry_backoff: UNCORROBORATED_RETRY_INITIAL,
            waiting: false,
            next_refresh: now,
            given_up: false,
            fast_until: None,
        }
    }
}

/// What the policy remembers of a peer whose set-aside expired without an answer.
#[derive(Debug, Clone, Copy)]
struct Escalation {
    /// The lifetime of its next set-aside.
    lifetime: Duration,
    expired_at: Instant,
}

/// The wait before the store is asked again about a peer that is not corroborated, doubled by every retry.
const UNCORROBORATED_RETRY_INITIAL: Duration = Duration::from_secs(1);

/// The longest wait between two such retries.
const UNCORROBORATED_RETRY_MAX: Duration = Duration::from_secs(30);

/// The wait between probes while a relayer is held (and not given up yet), and after it answered, for as long as the
/// judge needs to count it as a witness again: during a hold nothing else is sent to the peer, and it can be fresh
/// (an answer within the fresh window) only if it is probed.
pub const FAST_PROBE_EVERY: Duration = Duration::from_secs(1);

/// How often the pass of the store is repeated while a relayer stays set aside.
pub const REFRESH_EVERY: Duration = Duration::from_secs(10);

/// The shortest time between two passes for one relayer that a new witness may bring about.
pub const NEW_WITNESS_RETRY_MIN: Duration = Duration::from_secs(1);

/// How many times `set_aside_max` an escalated set-aside may last at most.
const MAX_ESCALATION_FACTOR: u32 = 8;

impl SetAsidePolicy {
    pub fn new(cfg: &ReturnRelayerSilenceConfig) -> Self {
        Self {
            cooldown: cfg.cooldown,
            probe_backoff_initial: cfg.probe_backoff_initial,
            probe_backoff_max: cfg.probe_backoff_max.max(cfg.probe_backoff_initial),
            set_aside_max: cfg.set_aside_max,
            hold: cfg.hold,
            quiet: cfg.silence_after.saturating_mul(2),
            set_aside: HashMap::new(),
            escalation: HashMap::new(),
            answered: HashMap::new(),
            deferred: HashSet::new(),
        }
    }

    /// Whether the policy holds the peer set aside.
    pub fn is_set_aside(&self, peer: &OffchainPublicKey) -> bool {
        self.set_aside.contains_key(peer)
    }

    /// Number of peers held set aside.
    pub fn set_aside_count(&self) -> usize {
        self.set_aside.len()
    }

    /// The peers held set aside.
    pub fn set_aside_peers(&self) -> impl Iterator<Item = &OffchainPublicKey> {
        self.set_aside.keys()
    }

    fn in_cooldown(&self, peer: &OffchainPublicKey, now: Instant) -> bool {
        self.answered
            .get(peer)
            .is_some_and(|at| now.saturating_duration_since(*at) < self.cooldown)
    }

    fn set_aside_now(&mut self, peer: OffchainPublicKey, now: Instant) {
        let lifetime = self.escalation.get(&peer).map_or(self.set_aside_max, |e| e.lifetime);
        self.set_aside
            .insert(peer, SetAside::new(now, self.probe_backoff_initial, lifetime));
    }

    /// Records that the store now refuses the SURBs of `peer`, as of `now`. The lifetime of the set-aside and its
    /// probe schedule start here: the first probe is due `probe_backoff_initial` after this, however late it is
    /// relative to the verdict. Only the first confirmation counts.
    pub fn silenced(&mut self, peer: &OffchainPublicKey, now: Instant) {
        let initial = self.probe_backoff_initial;
        let held = !self.hold.is_zero();
        if let Some(state) = self.set_aside.get_mut(peer)
            && state.confirmed_at.is_none()
        {
            state.confirmed_at = Some(now);
            state.next_probe = now + if held { FAST_PROBE_EVERY } else { initial };
            state.next_refresh = now + REFRESH_EVERY;
        }
    }

    /// The confirmed peers whose pass of the store is due again at `now`.
    pub fn refresh_due(&self, now: Instant) -> Vec<OffchainPublicKey> {
        self.set_aside
            .iter()
            .filter(|(_, state)| state.confirmed_at.is_some() && now >= state.next_refresh)
            .map(|(peer, _)| *peer)
            .collect()
    }

    /// The confirmed peers whose hold is over at `now` (`hold` after their confirmation) and that are not given up yet.
    /// None when the hold is off (zero): the first pass was a refuse pass.
    pub fn give_up_due(&self, now: Instant) -> Vec<OffchainPublicKey> {
        if self.hold.is_zero() {
            return Vec::new();
        }
        self.set_aside
            .iter()
            .filter(|(_, state)| {
                !state.given_up
                    && state
                        .confirmed_at
                        .is_some_and(|at| now.saturating_duration_since(at) >= self.hold)
            })
            .map(|(peer, _)| *peer)
            .collect()
    }

    /// Records that the store was told to give up the SURBs of `peer`: from now on its passes refuse.
    pub fn gave_up(&mut self, peer: &OffchainPublicKey) {
        if let Some(state) = self.set_aside.get_mut(peer) {
            state.given_up = true;
        }
    }

    /// Whether the peer's SURBs were given up.
    pub fn is_given_up(&self, peer: &OffchainPublicKey) -> bool {
        self.set_aside.get(peer).is_some_and(|state| state.given_up)
    }

    /// Records that the pass of the store was repeated for `peer` at `now`.
    pub fn refreshed(&mut self, peer: &OffchainPublicKey, now: Instant) {
        if let Some(state) = self.set_aside.get_mut(peer) {
            state.next_refresh = now + REFRESH_EVERY;
        }
    }

    /// Has the store asked at the next step: a waiting peer is asked now instead of at its next retry, a confirmed one
    /// gets its pass repeated. For when a new witness appears; the caller rate limits it.
    pub fn retry_now(&mut self, peer: &OffchainPublicKey, now: Instant) {
        if let Some(state) = self.set_aside.get_mut(peer) {
            if state.confirmed_at.is_some() {
                state.next_refresh = state.next_refresh.min(now);
            } else {
                state.retry_at = state.retry_at.min(now);
            }
        }
    }

    /// Records that the store did not set `peer` aside because no other first relayer of its stock is answering: the
    /// peer is *waiting*, nothing is refused, no probe is due and no eviction booked, as for any set-aside the store
    /// has not confirmed. The store is asked again after 1 s, then after twice the wait, up to 30 s, for as long as
    /// the verdict stands: an answer, a lapsed verdict or `set_aside_max` end the waiting. Returns whether this
    /// starts a waiting episode (for the log and the metric, once per episode).
    pub fn uncorroborated(&mut self, peer: &OffchainPublicKey, now: Instant) -> bool {
        let Some(state) = self.set_aside.get_mut(peer) else {
            return false;
        };
        if state.confirmed_at.is_some() {
            return false;
        }
        let first = !state.waiting;
        state.waiting = true;
        state.retry_at = now + state.retry_backoff;
        state.retry_backoff = state.retry_backoff.saturating_mul(2).min(UNCORROBORATED_RETRY_MAX);
        first
    }

    /// Whether the peer is waiting for corroboration.
    pub fn is_waiting(&self, peer: &OffchainPublicKey) -> bool {
        self.set_aside.get(peer).is_some_and(|state| state.waiting)
    }

    /// Takes the peer back because it answered: starts the cooldown.
    fn reinstate_answered(&mut self, peer: &OffchainPublicKey, now: Instant) -> Option<SetAsideAction> {
        let SetAside {
            since, confirmed_at, ..
        } = self.set_aside.remove(peer)?;
        // A peer the store never refused was not set aside in any way that counts: there is nothing to reinstate,
        // and no cooldown to start.
        confirmed_at?;
        self.answered.insert(*peer, now);
        // A peer that answers starts from the base lifetime again.
        self.escalation.remove(peer);
        Some(SetAsideAction::Reinstate {
            peer: *peer,
            reason: ReinstateReason::Answered,
            set_aside_for: now.saturating_duration_since(since),
        })
    }

    /// Records that a probe ping to `peer` went out at `now`: the next one is due after a doubled wait.
    pub fn probe_sent(&mut self, peer: &OffchainPublicKey, now: Instant) {
        let held = !self.hold.is_zero();
        let max = self.probe_backoff_max;
        if let Some(state) = self.set_aside.get_mut(peer) {
            if Self::probes_fast(state, held, now) {
                state.next_probe = now + FAST_PROBE_EVERY;
            } else {
                state.backoff = state.backoff.saturating_mul(2).min(max);
                state.next_probe = now + state.backoff;
            }
        }
    }

    /// Whether the peer is probed every [`FAST_PROBE_EVERY`]: while it is held and not given up, and for the time the
    /// judge needs to count it as a witness after an answer of it.
    fn probes_fast(state: &SetAside, hold_on: bool, now: Instant) -> bool {
        (hold_on && !state.given_up) || state.fast_until.is_some_and(|until| now < until)
    }

    /// Processes the events of one tick, and returns what to do.
    ///
    /// `is_silent` tells whether the judge still holds a verdict on a peer; it decides about the peers whose
    /// cooldown ended at this step. `answered_now` tells whether the judge saw the peer answer at this tick,
    /// verdict or not; `is_witness` whether it counts the peer as a witness at this tick
    /// ([`AckSilenceJudge::witnesses`]), which is what reinstates a confirmed set-aside peer.
    pub fn step(
        &mut self,
        now: Instant,
        events: &[AckSilenceEvent],
        is_silent: impl Fn(&OffchainPublicKey) -> bool,
        answered_now: impl Fn(&OffchainPublicKey) -> bool,
        is_witness: impl Fn(&OffchainPublicKey) -> bool,
    ) -> Vec<SetAsideAction> {
        let mut actions = Vec::new();
        for event in events {
            match event {
                AckSilenceEvent::BecameSilent { peer, .. } => {
                    if self.set_aside.contains_key(peer) {
                        continue;
                    }
                    // With a hold the verdict purges nothing, so a flapping relayer costs nothing by being held again:
                    // the cooldown defers only where a set-aside purges at the verdict (the hold is off).
                    if self.hold.is_zero() && self.in_cooldown(peer, now) {
                        self.deferred.insert(*peer);
                        actions.push(SetAsideAction::SilentInsideCooldown(*peer));
                    } else {
                        self.set_aside_now(*peer, now);
                        actions.push(SetAsideAction::SetAside(*peer));
                    }
                }
                AckSilenceEvent::AnsweringAgain { peer, .. } => {
                    self.deferred.remove(peer);
                    // An answer drops a peer that was never confirmed; a confirmed one waits to be a witness.
                    if self
                        .set_aside
                        .get(peer)
                        .is_some_and(|state| state.confirmed_at.is_none())
                    {
                        actions.extend(self.reinstate_answered(peer, now));
                    }
                }
                // The verdict is gone, and so is what a deferral waited for, and what a peer that was not set aside yet
                // waited for (corroboration, a key id). A set-aside peer the store refuses stays so.
                AckSilenceEvent::VerdictLapsed { peer, .. } => {
                    self.deferred.remove(peer);
                    if self
                        .set_aside
                        .get(peer)
                        .is_some_and(|state| state.confirmed_at.is_none())
                    {
                        self.set_aside.remove(peer);
                    }
                }
                _ => {}
            }
        }

        // An answer seen with no verdict standing, which `AnsweringAgain` does not cover, drops a peer that was not
        // confirmed. A confirmed peer is reinstated when it is a witness; an answer that is not enough only makes
        // the probes fast for as long as the judge needs.
        let answered = self
            .set_aside
            .iter()
            .filter(|(peer, _)| answered_now(peer))
            .map(|(peer, state)| (*peer, state.confirmed_at.is_some()))
            .collect::<Vec<_>>();
        let (quiet, hold_on) = (self.quiet, !self.hold.is_zero());
        for (peer, confirmed) in answered {
            if !confirmed {
                actions.extend(self.reinstate_answered(&peer, now));
            } else if let Some(state) = self.set_aside.get_mut(&peer) {
                let fast_before = Self::probes_fast(state, hold_on, now);
                state.fast_until = Some(now + quiet + FAST_PROBE_EVERY);
                if !fast_before {
                    state.next_probe = state.next_probe.min(now + FAST_PROBE_EVERY);
                }
            }
        }
        let witnesses = self
            .set_aside
            .iter()
            .filter(|(peer, state)| state.confirmed_at.is_some() && is_witness(peer))
            .map(|(peer, _)| *peer)
            .collect::<Vec<_>>();
        for peer in witnesses {
            actions.extend(self.reinstate_answered(&peer, now));
        }

        // A set-aside the store was never told about, for `set_aside_max` (no key id all that time), is dropped
        // silently: no escalation, no reinstatement.
        let unconfirmed = self
            .set_aside
            .iter()
            .filter(|(_, state)| {
                state.confirmed_at.is_none() && now.saturating_duration_since(state.since) >= self.set_aside_max
            })
            .map(|(peer, _)| *peer)
            .collect::<Vec<_>>();
        for peer in unconfirmed {
            self.set_aside.remove(&peer);
            actions.push(SetAsideAction::Dropped(peer));
        }

        let expired = self
            .set_aside
            .iter()
            .filter(|(_, state)| {
                state
                    .confirmed_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= state.lifetime)
            })
            .map(|(peer, _)| *peer)
            .collect::<Vec<_>>();
        for peer in expired {
            if let Some(SetAside {
                confirmed_at: Some(since),
                lifetime,
                ..
            }) = self.set_aside.remove(&peer)
            {
                // Expiring un-silences, so the SURBs that arrived meanwhile are spent into a peer that may still be
                // dead until it is judged again: the next set-aside lasts twice as long.
                self.escalation.insert(
                    peer,
                    Escalation {
                        lifetime: lifetime
                            .saturating_mul(2)
                            .min(self.set_aside_max.saturating_mul(MAX_ESCALATION_FACTOR)),
                        expired_at: now,
                    },
                );
                actions.push(SetAsideAction::Reinstate {
                    peer,
                    reason: ReinstateReason::Expired,
                    set_aside_for: now.saturating_duration_since(since),
                });
            }
        }

        // Peers whose verdict arrived inside their cooldown: once it is over they are set aside if the judge
        // still holds the verdict, and forgotten if it does not.
        let due = self
            .deferred
            .iter()
            .filter(|peer| !self.in_cooldown(peer, now))
            .copied()
            .collect::<Vec<_>>();
        for peer in due {
            self.deferred.remove(&peer);
            if is_silent(&peer) && !self.set_aside.contains_key(&peer) {
                self.set_aside_now(peer, now);
                actions.push(SetAsideAction::SetAside(peer));
            }
        }

        // The store is told again about the peers it was not told about yet: at every step while it has no key id
        // for them, on the retry schedule once it has said they are not corroborated.
        for (peer, state) in &self.set_aside {
            if state.confirmed_at.is_none()
                && now >= state.retry_at
                && !actions.contains(&SetAsideAction::SetAside(*peer))
            {
                actions.push(SetAsideAction::SetAside(*peer));
            }
        }

        // Probes that are due, for the peers the store refuses. The schedule moves only when the caller reports the
        // ping sent.
        actions.extend(
            self.set_aside
                .iter()
                .filter(|(_, state)| state.confirmed_at.is_some() && now >= state.next_probe)
                .map(|(peer, _)| SetAsideAction::Probe(*peer)),
        );

        let cooldown = self.cooldown;
        self.answered
            .retain(|_, at| now.saturating_duration_since(*at) < cooldown);
        let set_aside = &self.set_aside;
        self.escalation.retain(|peer, e| {
            set_aside.contains_key(peer) || now.saturating_duration_since(e.expired_at) < e.lifetime.saturating_mul(2)
        });
        actions
    }
}

/// The judge and the policy, driven one tick at a time.
///
/// Without `set_aside` the policy is absent and every tick returns no action: the judge runs in shadow mode.
#[derive(Debug)]
pub struct AckSilenceStep {
    judge: AckSilenceJudge,
    policy: Option<SetAsidePolicy>,
    set_aside_max: Duration,
    /// What the store was asked about each peer set aside or waiting in the current episode: a witness that was none
    /// at any earlier attempt of the episode is a reason to try again at once. Dropped with the episode, so bounded by
    /// the peers the policy holds, each with at most the witnesses there are.
    attempted: HashMap<OffchainPublicKey, Attempts>,
    /// When a waiting episode of a peer with stock was last counted and logged at info, kept for `set_aside_max`: an
    /// episode that lapses and starts again within it counts once.
    counted: HashMap<OffchainPublicKey, Instant>,
}

/// The attempts of the store at one relayer in the current episode (waiting, or since it was confirmed).
#[derive(Debug)]
struct Attempts {
    /// When the last one was made.
    last: Instant,
    /// The witnesses of all of them.
    seen: HashSet<OffchainPublicKey>,
    /// The last one found no SURB through the relayer at all: only the timer asks again, new witnesses or not.
    no_stock: bool,
}

impl AckSilenceStep {
    pub fn new(cfg: ReturnRelayerSilenceConfig) -> Self {
        Self {
            judge: AckSilenceJudge::new(cfg),
            policy: cfg.set_aside.then(|| SetAsidePolicy::new(&cfg)),
            set_aside_max: cfg.set_aside_max,
            attempted: HashMap::new(),
            counted: HashMap::new(),
        }
    }

    /// The peers whose answers vouch for a stock when another first relayer of it is set aside, at the tick just
    /// fed: the judge's witnesses ([`AckSilenceJudge::witnesses`]: fresh, and not just out of a silence), without the
    /// peers that are set aside or waiting for corroboration (the policy holds them), which includes the one being set
    /// aside.
    ///
    /// Empty when the detector does not act.
    pub fn answering_peers(&self) -> HashSet<OffchainPublicKey> {
        let Some(policy) = self.policy.as_ref() else {
            return HashSet::new();
        };
        self.judge
            .witnesses()
            .filter(|peer| !policy.is_set_aside(peer))
            .copied()
            .collect()
    }

    /// The judge, for its counts.
    pub fn judge(&self) -> &AckSilenceJudge {
        &self.judge
    }

    /// The policy, if the detector acts.
    pub fn policy(&self) -> Option<&SetAsidePolicy> {
        self.policy.as_ref()
    }

    /// Feeds one tick of cumulative totals; returns the judge's events and what to do about them.
    pub fn tick(
        &mut self,
        now: Instant,
        totals: impl IntoIterator<Item = (OffchainPublicKey, u64, u64)>,
    ) -> (Vec<AckSilenceEvent>, Vec<SetAsideAction>) {
        if let Some(policy) = self.policy.as_ref() {
            self.judge.retain_peers(policy.set_aside_peers().copied());
        }
        let events = self.judge.observe(now, totals);
        if let Some(policy) = self.policy.as_mut() {
            // A peer that has become a witness since the last attempt for a relayer is a reason to try that relayer
            // again at once (at most once a second per relayer): it may corroborate rings that were not.
            let witnesses = self
                .judge
                .witnesses()
                .filter(|peer| !policy.is_set_aside(peer))
                .copied()
                .collect::<HashSet<_>>();
            self.attempted.retain(|peer, _| policy.is_set_aside(peer));
            for (peer, attempts) in &self.attempted {
                if !attempts.no_stock
                    && now.saturating_duration_since(attempts.last) >= NEW_WITNESS_RETRY_MIN
                    && witnesses.iter().any(|witness| !attempts.seen.contains(witness))
                {
                    policy.retry_now(peer, now);
                }
            }
        }
        let mut actions = match self.policy.as_mut() {
            Some(policy) => {
                let judge = &self.judge;
                // Whose SURBs are spent again is decided by the same test that decides whose word counts for purging
                // others: fresh, and not just out of a silence (see `AckSilenceJudge::witnesses`).
                let witnesses = judge.witnesses().copied().collect::<HashSet<_>>();
                policy.step(
                    now,
                    &events,
                    |peer| judge.is_silent(peer),
                    |peer| judge.answered_now(peer),
                    |peer| witnesses.contains(peer),
                )
            }
            None => Vec::new(),
        };
        // Repeated whether or not somebody answers: a pass that finds no witness changes nothing (it never clears a
        // mark), so a blind node costs one scan of the rings every 10 s and no more.
        if let Some(policy) = self.policy.as_ref() {
            // The hold of a peer that is over is given up by a refuse pass, which does what a refresh would.
            let give_up = policy.give_up_due(now);
            actions.extend(
                policy
                    .refresh_due(now)
                    .into_iter()
                    .filter(|peer| !give_up.contains(peer))
                    .map(SetAsideAction::Refresh),
            );
            actions.extend(give_up.into_iter().map(SetAsideAction::GiveUp));
        }
        // A waiting episode that ended with an answer is over for good: the next one is counted again. One that ended
        // with a lapse, a drop or a re-judge stays counted for `set_aside_max`.
        let judge = &self.judge;
        self.counted.retain(|peer, _| !judge.answered_now(peer));
        // A peer that expired, or whose set-aside was dropped unconfirmed, is judged afresh: if it is dead and
        // still gets traffic, a new silence follows. A verdict left standing would never be emitted again.
        for action in &actions {
            match action {
                SetAsideAction::Reinstate {
                    peer,
                    reason: ReinstateReason::Expired,
                    ..
                }
                | SetAsideAction::Dropped(peer) => self.judge.forget(peer),
                _ => {}
            }
        }
        (events, actions)
    }

    /// Reports what [`apply_actions`] did, so that the schedule moves on: the probe pings that went out at `now`
    /// (a ping counts as sent once it is queued in the ping channel, whether or not it was ever answered), the peers
    /// the store now refuses, those it did not set aside for want of a witness, and those whose pass it repeated.
    ///
    /// Returns how many peers with stock began waiting for corroboration (counted, and logged once at info, per
    /// waiting episode; an episode that lapses and starts again within `set_aside_max` of the last counted one is not
    /// counted again). A peer with no SURB at all is only logged, at debug.
    pub fn applied(&mut self, applied: &Applied, now: Instant) -> usize {
        let witnesses = self.answering_peers();
        let Some(policy) = self.policy.as_mut() else {
            return 0;
        };
        applied.silenced.iter().for_each(|peer| policy.silenced(peer, now));
        applied.probed.iter().for_each(|peer| policy.probe_sent(peer, now));
        applied.refreshed.iter().for_each(|peer| policy.refreshed(peer, now));
        applied.gave_up.iter().for_each(|peer| {
            policy.gave_up(peer);
            policy.refreshed(peer, now);
        });
        let attempted = applied
            .silenced
            .iter()
            .chain(&applied.refreshed)
            .chain(&applied.gave_up)
            .map(|peer| (peer, false))
            .chain(applied.uncorroborated.iter().map(|(peer, stock)| (peer, *stock == 0)));
        for (peer, no_stock) in attempted {
            let attempts = self.attempted.entry(*peer).or_insert_with(|| Attempts {
                last: now,
                seen: HashSet::new(),
                no_stock,
            });
            attempts.last = now;
            attempts.no_stock = no_stock;
            attempts.seen.extend(witnesses.iter().copied());
        }
        let set_aside_max = self.set_aside_max;
        self.counted
            .retain(|_, at| now.saturating_duration_since(*at) < set_aside_max);
        let mut episodes = 0;
        for (peer, stock_sessions) in &applied.uncorroborated {
            policy.uncorroborated(peer, now);
            if *stock_sessions == 0 {
                tracing::debug!(
                    target: LOG_TARGET,
                    %peer,
                    "return relayer silent, not set aside: no SURB held through it"
                );
            } else if !self.counted.contains_key(peer) {
                self.counted.insert(*peer, now);
                episodes += 1;
                tracing::info!(
                    target: LOG_TARGET,
                    %peer,
                    stock_sessions,
                    "return relayer silent, not set aside: no other first relayer of its stock is answering"
                );
            } else {
                // Not the first of the episode (or of the last `set_aside_max`): the stamp stays that of the first.
                tracing::debug!(
                    target: LOG_TARGET,
                    %peer,
                    stock_sessions,
                    "return relayer still silent, not set aside: no other first relayer of its stock is answering"
                );
            }
        }
        episodes
    }
}

/// How often the missing key id of a peer is logged while it stays missing.
const UNRESOLVED_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// What [`apply_actions`] remembers between calls: the key id each peer was silenced by in the store, which is what
/// its reinstatement un-silences by, and when the missing key id of a peer was last logged.
#[derive(Debug, Default)]
pub struct SilencedIds {
    ids: HashMap<OffchainPublicKey, HoprKeyIdent>,
    unresolved_logged: HashMap<OffchainPublicKey, Instant>,
    /// Whether the first pass of a set-aside holds the SURBs (`hold` is not zero) instead of dropping them. The
    /// default is a store that drops them at once.
    hold: bool,
    /// The peers whose hold was given up: their passes refuse.
    given_up: HashSet<OffchainPublicKey>,
}

impl SilencedIds {
    /// The stance of the next pass for `peer`: hold, while the hold is on and not given up, else refuse.
    fn stance_of(&self, peer: &OffchainPublicKey) -> SetAsideStance {
        if self.hold && !self.given_up.contains(peer) {
            SetAsideStance::Hold
        } else {
            SetAsideStance::Refuse
        }
    }

    /// A memory whose set-asides hold the SURBs first (`hold`), or drop them at once.
    pub fn with_hold(hold: bool) -> Self {
        Self {
            hold,
            ..Self::default()
        }
    }

    /// The key id `peer` was silenced by.
    pub fn get(&self, peer: &OffchainPublicKey) -> Option<&HoprKeyIdent> {
        self.ids.get(peer)
    }

    /// Whether no peer is silenced.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Whether the missing key id of `peer` is to be logged now: the first time, then at most once a minute while it
    /// stays missing. Peers that were not asked about for two intervals are forgotten.
    fn should_log_unresolved(&mut self, peer: &OffchainPublicKey, now: Instant) -> bool {
        self.unresolved_logged
            .retain(|_, at| now.saturating_duration_since(*at) < UNRESOLVED_LOG_INTERVAL * 2);
        match self.unresolved_logged.get(peer) {
            Some(at) if now.saturating_duration_since(*at) < UNRESOLVED_LOG_INTERVAL => false,
            _ => {
                self.unresolved_logged.insert(*peer, now);
                true
            }
        }
    }
}

/// What [`apply_actions`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The peers a probe ping went out to.
    pub probed: Vec<OffchainPublicKey>,
    /// The peers the store now refuses.
    pub silenced: Vec<OffchainPublicKey>,
    /// The peers whose pass of the store was repeated ([`SetAsideAction::Refresh`]).
    pub refreshed: Vec<OffchainPublicKey>,
    /// The peers whose hold was given up ([`SetAsideAction::GiveUp`]).
    pub gave_up: Vec<OffchainPublicKey>,
    /// The peers the store did not set aside because no other first relayer of their stock is answering, with
    /// the number of rings (Sessions) that hold SURBs through them.
    pub uncorroborated: Vec<(OffchainPublicKey, usize)>,
}

/// How the purge of a set-aside went on the blocking pool.
enum Offloaded {
    Done(SetAsideOutcome),
    /// The pool refused the task before it ran.
    Refused(String),
    /// The task panicked.
    Panicked,
}

/// Runs the store's pass for `relayer` on the blocking pool ([`SurbStore::hold_relayer_aside`] or
/// [`SurbStore::set_aside_relayer`], by `stance`): one pass over the rings.
///
/// `spawn_blocking` hands a panic of the task on to whoever awaits it, so the await is guarded with `catch_unwind`.
/// That guard only has an effect where panics unwind: the workspace sets `panic = "abort"` for the `dev`,
/// `candidate` and `release` profiles, and in a node built with any of them a panic in the pass aborts the process
/// (all of the store's state is in memory, so nothing stale outlives it). The guard costs nothing and is kept for the
/// profiles that unwind, the test profile among them, where it keeps the detector task alive. A pass that is
/// cancelled (the task is dropped on shutdown) is simply lost, and so is its booking, which is acceptable at
/// shutdown.
async fn offload_set_aside<S: SurbStore + Send + 'static>(
    store: S,
    relayer: HoprKeyIdent,
    answering: HashSet<HoprKeyIdent>,
    stance: SetAsideStance,
) -> Offloaded {
    use futures::FutureExt;

    let pass = hopr_utils::parallelize::cpu::spawn_blocking(
        move || run_pass(&store, &relayer, &answering, stance),
        "surb_silence",
    );
    match std::panic::AssertUnwindSafe(pass).catch_unwind().await {
        Ok(Ok(outcome)) => Offloaded::Done(outcome),
        Ok(Err(error)) => Offloaded::Refused(error.to_string()),
        Err(_) => Offloaded::Panicked,
    }
}

fn run_pass<S: SurbStore>(
    store: &S,
    relayer: &HoprKeyIdent,
    answering: &HashSet<HoprKeyIdent>,
    stance: SetAsideStance,
) -> SetAsideOutcome {
    match stance {
        SetAsideStance::Hold => store.hold_relayer_aside(relayer, answering),
        SetAsideStance::Refuse => store.set_aside_relayer(relayer, answering),
    }
}

/// The store's pass for a set-aside: offloaded, and inline if the pool refuses it. `None` if it panicked and the
/// panic was caught (see [`offload_set_aside`]: only where panics unwind): nothing was booked. The rings the pass had
/// visited before the panic have lost their SURBs through the relayer without a booking (a refuse pass) or have them
/// held (a hold pass), and are marked, so with a refuse pass the Session levels of their pseudonyms over-state the
/// stock by that many SURBs. The policy asks again at the next step, and the pass does what is left.
async fn set_aside_pass<S, Fut>(
    store: &S,
    relayer: HoprKeyIdent,
    answering: HashSet<HoprKeyIdent>,
    stance: SetAsideStance,
    peer: &OffchainPublicKey,
    offload: impl FnOnce(S, HashSet<HoprKeyIdent>, SetAsideStance) -> Fut,
) -> Option<SetAsideOutcome>
where
    S: SurbStore + Clone,
    Fut: std::future::Future<Output = Offloaded>,
{
    match offload(store.clone(), answering.clone(), stance).await {
        Offloaded::Done(outcome) => Some(outcome),
        // A full pool refuses the task before it runs; waiting for a tick would only delay the pass.
        Offloaded::Refused(error) => {
            tracing::debug!(target: LOG_TARGET, %peer, %error, "blocking pool full, setting aside inline");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_pass(store, &relayer, &answering, stance)
            }))
            .inspect_err(|_| tracing::error!(target: LOG_TARGET, %peer, "the set-aside pass panicked"))
            .ok()
        }
        Offloaded::Panicked => {
            tracing::error!(target: LOG_TARGET, %peer, "the set-aside pass panicked, the relayer is not set aside");
            None
        }
    }
}

/// Takes the relayer back on the blocking pool ([`SurbStore::unsilence_relayer`] walks every ring), inline if the pool
/// refuses. `None` if it panicked (where panics unwind): the sweep of stale marks puts the held SURBs back.
async fn unsilence<S: SurbStore + Clone + Send + 'static>(
    store: &S,
    relayer: HoprKeyIdent,
    peer: &OffchainPublicKey,
) -> Option<Vec<ReturnedSurbs>> {
    use futures::FutureExt;

    let offloaded = store.clone();
    let task =
        hopr_utils::parallelize::cpu::spawn_blocking(move || offloaded.unsilence_relayer(&relayer), "surb_silence");
    match std::panic::AssertUnwindSafe(task).catch_unwind().await {
        Ok(Ok(returned)) => Some(returned),
        Ok(Err(error)) => {
            tracing::debug!(target: LOG_TARGET, %peer, %error, "blocking pool full, taking the relayer back inline");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.unsilence_relayer(&relayer))).ok()
        }
        Err(_) => {
            tracing::error!(target: LOG_TARGET, %peer, "taking the relayer back panicked");
            None
        }
    }
}

/// How often the sweep of stale marks of the store is due: as often as a set-aside pass is repeated, so that a mark a
/// race left behind lives for one refresh interval at most.
pub const SWEEP_EVERY: Duration = REFRESH_EVERY;

/// Runs the store's sweep of stale marks ([`SurbStore::clear_stale_marks`]) on the blocking pool, and logs what it
/// put back. Meant to be called by the task every [`SWEEP_EVERY`], whether or not a relayer is set aside.
pub async fn sweep_stale_marks<S: SurbStore + Clone + Send + 'static>(store: &S) {
    use futures::FutureExt;

    let swept = store.clone();
    let task = hopr_utils::parallelize::cpu::spawn_blocking(move || swept.clear_stale_marks(), "surb_silence");
    let returned = match std::panic::AssertUnwindSafe(task).catch_unwind().await {
        Ok(Ok(returned)) => returned,
        Ok(Err(error)) => {
            tracing::debug!(target: LOG_TARGET, %error, "blocking pool full, sweeping stale marks inline");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.clear_stale_marks())).unwrap_or_default()
        }
        Err(_) => {
            tracing::error!(target: LOG_TARGET, "the sweep of stale marks panicked");
            Vec::new()
        }
    };
    if !returned.is_empty() {
        let (sessions, shares, plain) = sum_returned(&returned);
        tracing::warn!(
            target: LOG_TARGET,
            sessions,
            shares,
            plain,
            "stale set-aside marks cleared, the SURBs they held are back in service"
        );
    }
}

fn sum_returned(returned: &[ReturnedSurbs]) -> (usize, usize, usize) {
    returned
        .iter()
        .fold((returned.len(), 0, 0), |(sessions, shares, plain), r| {
            (sessions, shares + r.counts.shares, plain + r.counts.plain)
        })
}

/// The key ids of the peers in `answering`, without the peer itself and without its own id.
fn answering_key_ids(
    answering: &HashSet<OffchainPublicKey>,
    peer: &OffchainPublicKey,
    relayer: HoprKeyIdent,
    key_to_id: &impl Fn(&OffchainPublicKey) -> Option<HoprKeyIdent>,
) -> HashSet<HoprKeyIdent> {
    answering
        .iter()
        .filter(|other| *other != peer)
        .filter_map(key_to_id)
        .filter(|id| *id != relayer)
        .collect()
}

/// Books what a pass purged against the Sessions of the pseudonyms; returns how many Sessions there were, and the
/// share-bearing and share-less SURBs purged.
fn book_purged(
    purged: Vec<(HoprPseudonym, hopr_protocol_hopr::DiscardedSurbs)>,
    book_evicted: &impl Fn(&HoprPseudonym, u64) -> bool,
) -> (usize, usize, usize) {
    let (mut sessions, mut shares, mut plain) = (0, 0, 0);
    for (pseudonym, discarded) in purged {
        shares += discarded.shares;
        plain += discarded.plain;
        if book_evicted(&pseudonym, discarded.total() as u64) {
            sessions += 1;
        }
    }
    (sessions, shares, plain)
}

/// The counts of what a hold pass moved aside: rings, share-bearing, share-less. Nothing is booked for them.
fn sum_held(held: &[(HoprPseudonym, hopr_protocol_hopr::DiscardedSurbs)]) -> (usize, usize, usize) {
    held.iter()
        .fold((held.len(), 0, 0), |(sessions, shares, plain), (_, d)| {
            (sessions, shares + d.shares, plain + d.plain)
        })
}

/// Applies the actions to the SURB store and the Sessions, and returns what was done.
///
/// `key_to_id` maps a peer to the identifier its SURBs carry as their first relayer. A peer it does not know yet is
/// left for the next step, which the policy asks again for ([`SetAsidePolicy`] re-emits `SetAside` until told it was
/// silenced), so that a mapping that appears late still gets the peer silenced. `answering` holds the peers whose
/// answers vouch for a stock ([`AckSilenceStep::answering_peers`]), mapped to key ids the same way. `silenced_ids`
/// holds the identifier of each peer silenced in the store, and is what a reinstatement un-silences by: looking the
/// key up again could fail after it had succeeded, and leave the store silenced for good. `ping` sends a probe ping
/// to a peer and says whether it went out. `book_evicted` books `count` SURBs, which the store dropped, as evicted
/// in the Session of the pseudonym, and says whether there was one (a pseudonym with no Session is skipped).
///
/// A set-aside is one call of the store, which walks every ring and so runs on the blocking pool and not on the task's
/// runtime worker. With the hold on ([`SilencedIds::with_hold`]) the first pass and the repeats before the hold is
/// over are *hold* passes ([`SurbStore::hold_relayer_aside`]): the SURBs through the relayer stay in the rings, unused
/// and **unbooked**, since the Session's level report cannot be corrected downwards; they are booked when they are
/// dropped, by the *refuse* pass of [`SetAsideAction::GiveUp`] and the passes after it. An answer inside the hold takes
/// the relayer back ([`SetAsideAction::Reinstate`]) and the SURBs go back to the places their arrival gives them.
/// The store marks a ring, and so stops spending the relayer's SURBs there, only at the end of the pass, and only if
/// the ring is corroborated (holds a SURB through an answering relayer too): a relayer that nobody corroborates must
/// not be refused, not even for a moment, since it gains nothing and costs the stock. The price is that the refusal
/// starts after the pool's queue delay plus one pass; the SURBs through the relayer that come up meanwhile are spent
/// as before the verdict.
#[allow(clippy::too_many_arguments)]
pub async fn apply_actions<S: SurbStore + Clone + Send + 'static>(
    actions: &[SetAsideAction],
    now: Instant,
    store: &S,
    key_to_id: impl Fn(&OffchainPublicKey) -> Option<HoprKeyIdent>,
    answering: &HashSet<OffchainPublicKey>,
    silenced_ids: &mut SilencedIds,
    book_evicted: impl Fn(&HoprPseudonym, u64) -> bool,
    mut ping: impl FnMut(&OffchainPublicKey) -> bool,
) -> Applied {
    apply_actions_with(
        actions,
        now,
        store,
        key_to_id,
        answering,
        silenced_ids,
        book_evicted,
        &mut ping,
        |store, relayer, answering, stance| offload_set_aside(store, relayer, answering, stance),
    )
    .await
}

// The injected offload is what lets the tests drive the pool's refusal; the rest is `apply_actions`' own list.
#[allow(clippy::too_many_arguments)]
async fn apply_actions_with<S, Fut>(
    actions: &[SetAsideAction],
    now: Instant,
    store: &S,
    key_to_id: impl Fn(&OffchainPublicKey) -> Option<HoprKeyIdent>,
    answering: &HashSet<OffchainPublicKey>,
    silenced_ids: &mut SilencedIds,
    book_evicted: impl Fn(&HoprPseudonym, u64) -> bool,
    ping: &mut impl FnMut(&OffchainPublicKey) -> bool,
    offload: impl Fn(S, HoprKeyIdent, HashSet<HoprKeyIdent>, SetAsideStance) -> Fut,
) -> Applied
where
    S: SurbStore + Clone + Send + 'static,
    Fut: std::future::Future<Output = Offloaded>,
{
    let mut applied = Applied::default();
    for action in actions {
        match action {
            SetAsideAction::SetAside(peer) => {
                let Some(relayer) = silenced_ids.get(peer).copied().or_else(|| key_to_id(peer)) else {
                    // Asked again at every tick until the mapping appears: said once, then once a minute.
                    if silenced_ids.should_log_unresolved(peer, now) {
                        tracing::debug!(target: LOG_TARGET, %peer, "return relayer has no key id, not set aside");
                    }
                    continue;
                };
                silenced_ids.unresolved_logged.remove(peer);
                let answering_ids = answering_key_ids(answering, peer, relayer, &key_to_id);
                let stance = silenced_ids.stance_of(peer);
                let outcome = set_aside_pass(
                    store,
                    relayer,
                    answering_ids.clone(),
                    stance,
                    peer,
                    |store, ids, stance| offload(store, relayer, ids, stance),
                )
                .await;
                let (purged, held, kept_rings, marked_rings) = match outcome {
                    Some(SetAsideOutcome::SetAside {
                        purged,
                        held,
                        kept_rings,
                        marked_rings,
                    }) => (purged, held, kept_rings, marked_rings),
                    Some(SetAsideOutcome::Uncorroborated { stock_rings }) => {
                        applied.uncorroborated.push((*peer, stock_rings));
                        continue;
                    }
                    None => continue,
                };
                silenced_ids.ids.insert(*peer, relayer);
                applied.silenced.push(*peer);
                let (sessions, shares, plain) = book_purged(purged, &book_evicted);
                if stance == SetAsideStance::Hold {
                    let (held_sessions, held_shares, held_plain) = sum_held(&held);
                    tracing::info!(
                        target: LOG_TARGET,
                        %peer,
                        sessions = held_sessions,
                        shares = held_shares,
                        plain = held_plain,
                        // What a hold pass purged in a ring that refuses the relayer already (0 normally); booked.
                        purged_shares = shares,
                        purged_plain = plain,
                        marked_rings,
                        kept_rings,
                        answering = answering_ids.len(),
                        "return relayer held aside"
                    );
                } else {
                    tracing::info!(
                        target: LOG_TARGET,
                        %peer,
                        sessions,
                        shares,
                        plain,
                        marked_rings,
                        kept_rings,
                        answering = answering_ids.len(),
                        "return relayer set aside"
                    );
                }
            }
            SetAsideAction::Refresh(peer) | SetAsideAction::GiveUp(peer) => {
                let Some(relayer) = silenced_ids.get(peer).copied() else {
                    continue;
                };
                let giving_up = matches!(action, SetAsideAction::GiveUp(_));
                let answering_ids = answering_key_ids(answering, peer, relayer, &key_to_id);
                let stance = if giving_up {
                    SetAsideStance::Refuse
                } else {
                    silenced_ids.stance_of(peer)
                };
                let outcome = set_aside_pass(store, relayer, answering_ids, stance, peer, |store, ids, stance| {
                    offload(store, relayer, ids, stance)
                })
                .await;
                // A pass that panicked is asked for again at the next step.
                let Some(outcome) = outcome else { continue };
                if giving_up {
                    applied.gave_up.push(*peer);
                    silenced_ids.given_up.insert(*peer);
                } else {
                    applied.refreshed.push(*peer);
                }
                match outcome {
                    SetAsideOutcome::SetAside {
                        purged,
                        held,
                        marked_rings,
                        kept_rings,
                    } => {
                        let (held_sessions, held_shares, held_plain) = sum_held(&held);
                        if held_shares + held_plain > 0 {
                            tracing::info!(
                                target: LOG_TARGET,
                                %peer,
                                sessions = held_sessions,
                                shares = held_shares,
                                plain = held_plain,
                                marked_rings,
                                kept_rings,
                                "return relayer held aside in more rings"
                            );
                        }
                        let (sessions, shares, plain) = book_purged(purged, &book_evicted);
                        if giving_up {
                            if shares + plain > 0 {
                                tracing::info!(
                                    target: LOG_TARGET,
                                    %peer,
                                    sessions,
                                    shares,
                                    plain,
                                    marked_rings,
                                    kept_rings,
                                    "return relayer given up"
                                );
                            } else {
                                tracing::debug!(
                                    target: LOG_TARGET,
                                    %peer,
                                    marked_rings,
                                    kept_rings,
                                    "return relayer given up, nothing held"
                                );
                            }
                        } else if shares + plain > 0 {
                            tracing::info!(
                                target: LOG_TARGET,
                                %peer,
                                sessions,
                                shares,
                                plain,
                                marked_rings,
                                kept_rings,
                                "return relayer set aside in more rings"
                            );
                        }
                    }
                    SetAsideOutcome::Uncorroborated { stock_rings } => tracing::debug!(
                        target: LOG_TARGET,
                        %peer,
                        stock_rings,
                        "return relayer set-aside pass found no ring that is corroborated or marked"
                    ),
                }
            }
            SetAsideAction::Reinstate {
                peer,
                reason,
                set_aside_for,
            } => {
                silenced_ids.given_up.remove(peer);
                match silenced_ids.ids.remove(peer) {
                    Some(relayer) => {
                        if let Some(returned) = unsilence(store, relayer, peer).await
                            && !returned.is_empty()
                        {
                            let (sessions, shares, plain) = sum_returned(&returned);
                            let held_for = returned
                                .iter()
                                .map(|r| now.saturating_duration_since(r.since))
                                .max()
                                .unwrap_or_default();
                            tracing::info!(
                                target: LOG_TARGET,
                                %peer,
                                sessions,
                                shares,
                                plain,
                                held_for_ms = held_for.as_millis() as u64,
                                "return relayer taken back"
                            );
                        }
                    }
                    None => tracing::debug!(target: LOG_TARGET, %peer, "return relayer was never silenced"),
                }
                tracing::info!(
                    target: LOG_TARGET,
                    %peer,
                    %reason,
                    set_aside_for_ms = set_aside_for.as_millis() as u64,
                    "return relayer reinstated"
                );
            }
            SetAsideAction::Dropped(peer) => {
                silenced_ids.unresolved_logged.remove(peer);
                tracing::debug!(
                    target: LOG_TARGET,
                    %peer,
                    "return relayer never got a key id, set-aside dropped"
                );
            }
            SetAsideAction::Probe(peer) => {
                if ping(peer) {
                    applied.probed.push(*peer);
                }
            }
            SetAsideAction::SilentInsideCooldown(peer) => {
                tracing::debug!(
                    target: LOG_TARGET,
                    %peer,
                    "return relayer silent again inside the cooldown, not set aside"
                );
            }
        }
    }
    applied
}

/// Sends probe pings without waiting for them: the request goes into the node's manual ping channel with
/// `try_send`, and the answers are collected on later ticks.
///
/// What the ping returns is of no use to the verdict, the peer's acknowledgment is, so a result is only logged,
/// at debug.
pub struct ProbePinger {
    tx: HeartbeatSendPingTx,
    /// How long an unanswered request is kept before it is forgotten.
    keep: Duration,
    pending: Vec<(OffchainPublicKey, Instant, Receiver<PingQueryResult>)>,
}

/// Most unanswered requests kept; the oldest is forgotten beyond it.
const MAX_PENDING_PROBES: usize = 64;

impl ProbePinger {
    /// `timeout` is the node's ping timeout; the result is waited for twice that.
    pub fn new(tx: HeartbeatSendPingTx, timeout: Duration) -> Self {
        Self {
            tx,
            keep: timeout.saturating_mul(2),
            pending: Vec::new(),
        }
    }

    /// Queues a ping to `peer`. Returns false, and sends nothing, if the channel is full or closed.
    pub fn send(&mut self, peer: &OffchainPublicKey, now: Instant) -> bool {
        let (tx, rx) = futures::channel::mpsc::channel::<PingQueryResult>(1);
        if let Err(error) = self.tx.try_send((*peer, PingQueryReplier::new(tx))) {
            tracing::debug!(target: LOG_TARGET, %peer, %error, "return relayer probe not sent, ping channel unavailable");
            return false;
        }
        if self.pending.len() >= MAX_PENDING_PROBES {
            self.pending.remove(0);
        }
        self.pending.push((*peer, now, rx));
        tracing::debug!(target: LOG_TARGET, %peer, "return relayer probe sent");
        true
    }

    /// Collects the results that have come in, logs them, and forgets the requests that are too old.
    pub fn poll(&mut self, now: Instant) {
        let keep = self.keep;
        self.pending.retain_mut(|(peer, sent, rx)| match rx.try_recv() {
            Ok(result) => {
                tracing::debug!(
                    target: LOG_TARGET,
                    %peer,
                    answered = result.is_ok(),
                    after_ms = now.saturating_duration_since(*sent).as_millis() as u64,
                    "return relayer probe finished"
                );
                false
            }
            Err(futures::channel::mpsc::TryRecvError::Closed) => false,
            Err(_) => now.saturating_duration_since(*sent) < keep,
        });
    }

    /// Number of requests still waiting for a result.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}
