//! Acting on the verdicts of the [ack silence judge](super::ack_silence) at the replying node.
//!
//! A relayer judged silent is *set aside* as the first hop of return paths: the SURB store drops the SURBs
//! it holds through it and stops spending them (see [`SurbStore::set_aside_relayer`]), and the Sessions
//! those SURBs belonged to are told they are gone.
//!
//! # The common-mode guard
//!
//! Purging a relayer's SURBs only helps when healthy SURBs remain to be spent instead. When every first relayer of a
//! stock is silent (an outage that all of them share), the purge gains nothing and costs the stock the Exit needs
//! when the path returns. So a relayer is set aside in a ring only when another first return relayer of the same
//! stock, a *witness*, is answering. The store checks it per ring, in the one pass that also does the purge, against
//! the key ids of the peers [`AckSilenceStep::answering_peers`] names: the judge's witnesses
//! ([`AckSilenceJudge::witnesses`]: fresh, and not just out of a silence of their own, so that a relayer that has only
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
//! Once a ring is marked the relayer is confirmed, and the pass is repeated every [`REFRESH_EVERY`] (and at the same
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
//! A set-aside ends in exactly two ways: the peer is seen to answer, or it expires after `set_aside_max` (doubled by
//! every expiry the peer lets pass without answering, up to eight times, so that a peer that is gone for good costs
//! ever fewer purge cycles).
//! Nothing else the judge says about it counts. In particular a lapsed verdict (the node went blind, as an idle
//! node does every few seconds, or the judge dropped the peer as idle) says nothing about the peer, and
//! reinstating on it would send the next burst of replies through a dead relayer again, to purge them again.
//!
//! A set-aside relayer gets no SURB traffic, so it could never be seen answering again. It is pinged instead:
//! the policy asks for a [`Probe`](SetAsideAction::Probe) when one is due, and a ping is an ordinary zero-hop
//! packet to the peer as next hop, which spends no SURB and carries no Session data. The peer's
//! acknowledgment of it is what the judge sees as an answer ([`AckSilenceJudge::answered_now`]); the ping's own
//! result is only logged. The judge does not drop a set-aside peer as idle
//! ([`AckSilenceJudge::retain_peers`]), so that no answer goes unseen.
//!
//! Operational facts. A relayer whose link was cut and is back stays set aside until the next probe is acknowledged,
//! which is up to `probe_backoff_max` (25 s by default) away: meanwhile the SURBs through it that reach the head of a
//! ring are discarded, and the share a SURB carries with them. The clocks of a set-aside (the probe schedule and its
//! lifetime) start when the store is told to refuse the relayer, which can be later than the verdict if its key id
//! cannot be resolved yet; a set-aside that is never confirmed is dropped after `set_aside_max`.
//!
//! A ring that is evicted and rebuilt for the same pseudonym, or that is folded into an admitted ring between the two
//! halves of a pass (the quarantine pass and the admitted pass), is unmarked until the next pass, at most
//! [`REFRESH_EVERY`] away (sooner on a new witness): the SURBs through the relayer are used there meanwhile.
//!
//! The pass runs on the blocking pool behind a `catch_unwind`. The guard only has an effect where panics unwind:
//! the workspace sets `panic = "abort"` for the `dev`, `candidate` and `release` profiles, so in a node a panic in the
//! pass aborts the process, and since all state is in memory nothing stale survives the restart. The guard is kept,
//! at no cost, for the profiles that do unwind (the test profile); a pass that panicked is asked for again at the
//! next step.
//!
//! The pieces are kept apart so that each can be tested alone: [`SetAsidePolicy`] is pure and turns judge
//! events into [`SetAsideAction`]s with the time passed in, [`AckSilenceStep`] is the judge and the policy
//! driven together one tick at a time, and [`apply_actions`] does the only I/O, on a store and two lookups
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
use hopr_protocol_hopr::{SetAsideOutcome, SurbStore};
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
    /// A probe of the set-aside peer is due: send it a ping, and tell the policy it went
    /// ([`SetAsidePolicy::probe_sent`]). Asked again at every step until it has.
    Probe(OffchainPublicKey),
    /// The peer was judged silent inside the cooldown of its last reinstatement and is left alone for now.
    /// Informative: nothing is to be done.
    SilentInsideCooldown(OffchainPublicKey),
}

/// Turns judge events into [`SetAsideAction`]s and holds the cooldown and the probe schedule. Pure: no I/O,
/// time comes in.
///
/// * `BecameSilent` sets the peer aside, unless it was reinstated because it answered less than `cooldown` ago. A peer
///   that proved alive and goes silent again that soon is deferred, and set aside at the first step after the cooldown
///   if the judge still holds it silent then, without a new `BecameSilent`, which the judge emits only once per
///   verdict. A deferral ends with the verdict: an answer or a lapse drops it.
/// * A set-aside peer is reinstated when it is seen to answer (`AnsweringAgain`, or `answered_now` with no verdict
///   standing), which starts the cooldown; or when it has been set aside for `set_aside_max`, which does not. Only an
///   answer that reinstates starts a cooldown: an answer from a peer that was merely deferred must not push the end of
///   its cooldown out, or a relayer that answers once in a while would never be set aside.
/// * `VerdictLapsed` changes nothing for a set-aside peer, it stays set aside and keeps being probed.
/// * A set-aside peer is probed: the first probe is due `probe_backoff_initial` after it was set aside, and every probe
///   sent doubles the wait up to `probe_backoff_max`. A probe counts as sent once the ping request is queued in the
///   node's ping channel (neither the ping nor its result is waited for). One the caller could not queue leaves the
///   schedule alone and is asked again at the next step. Probes are due only once the store refuses the peer. The
///   schedule is dropped with the peer's reinstatement, and a later set-aside starts a fresh one.
/// * A set-aside whose lifetime (`set_aside_max`, doubled by every expiry without an answer up to eight times, reset by
///   an answer) is over ends without a cooldown. The doubling of a peer that is not set aside again within twice the
///   lifetime that followed is forgotten.
#[derive(Debug)]
pub struct SetAsidePolicy {
    cooldown: Duration,
    probe_backoff_initial: Duration,
    probe_backoff_max: Duration,
    set_aside_max: Duration,
    /// Peers set aside.
    set_aside: HashMap<OffchainPublicKey, SetAside>,
    /// Peers whose last set-aside expired without an answer, and what the next lasts. Forgotten once the peer was
    /// not set aside again within twice that lifetime after the expiry.
    escalation: HashMap<OffchainPublicKey, Escalation>,
    /// When peers were last reinstated by an answer; kept for `cooldown`.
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
        if let Some(state) = self.set_aside.get_mut(peer)
            && state.confirmed_at.is_none()
        {
            state.confirmed_at = Some(now);
            state.next_probe = now + initial;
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
        if let Some(state) = self.set_aside.get_mut(peer) {
            state.backoff = state.backoff.saturating_mul(2).min(self.probe_backoff_max);
            state.next_probe = now + state.backoff;
        }
    }

    /// Processes the events of one tick, and returns what to do.
    ///
    /// `is_silent` tells whether the judge still holds a verdict on a peer; it decides about the peers whose
    /// cooldown ended at this step. `answered_now` tells whether the judge saw the peer answer at this tick,
    /// verdict or not.
    pub fn step(
        &mut self,
        now: Instant,
        events: &[AckSilenceEvent],
        is_silent: impl Fn(&OffchainPublicKey) -> bool,
        answered_now: impl Fn(&OffchainPublicKey) -> bool,
    ) -> Vec<SetAsideAction> {
        let mut actions = Vec::new();
        for event in events {
            match event {
                AckSilenceEvent::BecameSilent { peer, .. } => {
                    if self.set_aside.contains_key(peer) {
                        continue;
                    }
                    if self.in_cooldown(peer, now) {
                        self.deferred.insert(*peer);
                        actions.push(SetAsideAction::SilentInsideCooldown(*peer));
                    } else {
                        self.set_aside_now(*peer, now);
                        actions.push(SetAsideAction::SetAside(*peer));
                    }
                }
                AckSilenceEvent::AnsweringAgain { peer, .. } => {
                    self.deferred.remove(peer);
                    actions.extend(self.reinstate_answered(peer, now));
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

        // An answer seen with no verdict standing, which `AnsweringAgain` does not cover.
        let answered = self
            .set_aside
            .keys()
            .filter(|peer| answered_now(peer))
            .copied()
            .collect::<Vec<_>>();
        for peer in answered {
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
                policy.step(
                    now,
                    &events,
                    |peer| judge.is_silent(peer),
                    |peer| judge.answered_now(peer),
                )
            }
            None => Vec::new(),
        };
        // Repeated whether or not somebody answers: a pass that finds no witness changes nothing (it never clears a
        // mark), so a blind node costs one scan of the rings every 10 s and no more.
        if let Some(policy) = self.policy.as_ref() {
            actions.extend(policy.refresh_due(now).into_iter().map(SetAsideAction::Refresh));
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
        let attempted = applied
            .silenced
            .iter()
            .chain(&applied.refreshed)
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
}

impl SilencedIds {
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

/// Runs [`SurbStore::set_aside_relayer`] for `relayer` on the blocking pool: one pass over the rings.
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
) -> Offloaded {
    use futures::FutureExt;

    let pass = hopr_utils::parallelize::cpu::spawn_blocking(
        move || store.set_aside_relayer(&relayer, &answering),
        "surb_silence",
    );
    match std::panic::AssertUnwindSafe(pass).catch_unwind().await {
        Ok(Ok(outcome)) => Offloaded::Done(outcome),
        Ok(Err(error)) => Offloaded::Refused(error.to_string()),
        Err(_) => Offloaded::Panicked,
    }
}

/// The store's pass for a set-aside: offloaded, and inline if the pool refuses it. `None` if it panicked and the
/// panic was caught (see [`offload_set_aside`]: only where panics unwind): nothing was booked. The rings the pass had
/// visited before the panic have lost their SURBs through the relayer without a booking (and are marked), so the
/// Session levels of their pseudonyms over-state the stock by that many SURBs. The policy asks again at the next
/// step, and the pass purges what is left.
async fn set_aside_pass<S, Fut>(
    store: &S,
    relayer: HoprKeyIdent,
    answering: HashSet<HoprKeyIdent>,
    peer: &OffchainPublicKey,
    offload: impl FnOnce(S, HashSet<HoprKeyIdent>) -> Fut,
) -> Option<SetAsideOutcome>
where
    S: SurbStore + Clone,
    Fut: std::future::Future<Output = Offloaded>,
{
    match offload(store.clone(), answering.clone()).await {
        Offloaded::Done(outcome) => Some(outcome),
        // A full pool refuses the task before it runs; waiting for a tick would only delay the pass.
        Offloaded::Refused(error) => {
            tracing::debug!(target: LOG_TARGET, %peer, %error, "blocking pool full, setting aside inline");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                store.set_aside_relayer(&relayer, &answering)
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
/// A set-aside is one call of [`SurbStore::set_aside_relayer`], which walks every ring and so runs on the blocking
/// pool and not on the task's runtime worker. The store marks the relayer, and so starts to refuse its SURBs, only
/// at the end of that pass, and only if some ring is corroborated (holds a SURB through an answering relayer too): a
/// relayer that nobody corroborates must not be refused, not even for a moment, since refusing it gains nothing and
/// costs the stock. The price is that the refusal starts after the pool's queue delay plus one pass, where the mark
/// used to come first; the SURBs through the relayer that come up meanwhile are spent as before the verdict.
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
        |store, relayer, answering| offload_set_aside(store, relayer, answering),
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
    offload: impl Fn(S, HoprKeyIdent, HashSet<HoprKeyIdent>) -> Fut,
) -> Applied
where
    S: SurbStore + Clone,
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
                let outcome = set_aside_pass(store, relayer, answering_ids.clone(), peer, |store, ids| {
                    offload(store, relayer, ids)
                })
                .await;
                let (purged, kept_rings, marked_rings) = match outcome {
                    Some(SetAsideOutcome::SetAside {
                        purged,
                        kept_rings,
                        marked_rings,
                    }) => (purged, kept_rings, marked_rings),
                    Some(SetAsideOutcome::Uncorroborated { stock_rings }) => {
                        applied.uncorroborated.push((*peer, stock_rings));
                        continue;
                    }
                    None => continue,
                };
                silenced_ids.ids.insert(*peer, relayer);
                applied.silenced.push(*peer);
                let (sessions, shares, plain) = book_purged(purged, &book_evicted);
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
            SetAsideAction::Refresh(peer) => {
                let Some(relayer) = silenced_ids.get(peer).copied() else {
                    continue;
                };
                let answering_ids = answering_key_ids(answering, peer, relayer, &key_to_id);
                let outcome = set_aside_pass(store, relayer, answering_ids, peer, |store, ids| {
                    offload(store, relayer, ids)
                })
                .await;
                // A pass that panicked is asked for again at the next step.
                let Some(outcome) = outcome else { continue };
                applied.refreshed.push(*peer);
                match outcome {
                    SetAsideOutcome::SetAside {
                        purged,
                        marked_rings,
                        kept_rings,
                    } => {
                        let (sessions, shares, plain) = book_purged(purged, &book_evicted);
                        if shares + plain > 0 {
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
                match silenced_ids.ids.remove(peer) {
                    Some(relayer) => store.unsilence_relayer(&relayer),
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

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::atomic::Ordering};

    use anyhow::Context;
    use hopr_api::types::{
        crypto::{
            crypto_traits::Randomizable,
            prelude::{Keypair, OffchainKeypair},
        },
        internal::routing::SurbMatcher,
    };
    use hopr_crypto_packet::prelude::HoprSurb;
    use hopr_protocol_hopr::MemorySurbStore;
    use hopr_transport_session::AtomicSurbFlowEstimator;

    use super::*;
    use crate::protocol::ack_silence::LapseReason;

    fn peer() -> OffchainPublicKey {
        *OffchainKeypair::random().public()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn silent(peer: OffchainPublicKey) -> AckSilenceEvent {
        AckSilenceEvent::BecameSilent {
            peer,
            sent_in_gap: 16,
            gap: ms(2000),
            wall: ms(2000),
            censored: false,
            last_ack_age: None,
        }
    }

    fn answering(peer: OffchainPublicKey) -> AckSilenceEvent {
        AckSilenceEvent::AnsweringAgain {
            peer,
            silent_for: ms(1000),
        }
    }

    fn lapsed(peer: OffchainPublicKey, reason: LapseReason) -> AckSilenceEvent {
        AckSilenceEvent::VerdictLapsed {
            peer,
            silent_for: ms(1000),
            reason,
        }
    }

    const COOLDOWN: Duration = Duration::from_secs(30);

    fn policy() -> SetAsidePolicy {
        SetAsidePolicy::new(&ReturnRelayerSilenceConfig::default())
    }

    /// One step of the policy with the judge saying `silent` and `answered` about every peer, and the store
    /// silencing every peer that is asked to be.
    fn step(
        policy: &mut SetAsidePolicy,
        now: Instant,
        events: &[AckSilenceEvent],
        silent: bool,
        answered: bool,
    ) -> Vec<SetAsideAction> {
        let actions = policy.step(now, events, |_| silent, |_| answered);
        for action in &actions {
            if let SetAsideAction::SetAside(peer) = action {
                policy.silenced(peer, now);
            }
        }
        actions
    }

    /// As [`step`], and every probe asked for goes out.
    fn step_sending(
        policy: &mut SetAsidePolicy,
        now: Instant,
        events: &[AckSilenceEvent],
        silent: bool,
        answered: bool,
    ) -> Vec<SetAsideAction> {
        let actions = step(policy, now, events, silent, answered);
        for action in &actions {
            if let SetAsideAction::Probe(peer) = action {
                policy.probe_sent(peer, now);
            }
        }
        actions
    }

    fn without_probes(actions: Vec<SetAsideAction>) -> Vec<SetAsideAction> {
        actions
            .into_iter()
            .filter(|a| !matches!(a, SetAsideAction::Probe(_)))
            .collect()
    }

    fn reinstated(peer: OffchainPublicKey, reason: ReinstateReason, set_aside_for: Duration) -> SetAsideAction {
        SetAsideAction::Reinstate {
            peer,
            reason,
            set_aside_for,
        }
    }

    #[test]
    fn a_silent_peer_is_set_aside_and_an_answer_reinstates_it() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t0, &[silent(a)], true, false)
        );
        assert!(policy.is_set_aside(&a));
        // The judge reports the answer twice, as an event and as the predicate: one action.
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, ms(1000))],
            step(&mut policy, t0 + ms(1000), &[answering(a)], true, true)
        );
        assert!(!policy.is_set_aside(&a));
    }

    #[test]
    fn an_answer_seen_without_a_standing_verdict_reinstates_and_starts_the_cooldown() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        // The verdict lapsed (blind node); the peer is still set aside, and then it answers.
        assert!(
            without_probes(step(
                &mut policy,
                t0 + ms(500),
                &[lapsed(a, LapseReason::Blind)],
                false,
                false
            ))
            .is_empty()
        );
        assert!(policy.is_set_aside(&a));
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, ms(3000))],
            without_probes(step(&mut policy, t0 + ms(3000), &[], false, true))
        );
        // The cooldown runs from the answer: a silence 10 s later is deferred.
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(13_000), &[silent(a)], true, false)
        );
    }

    #[test]
    fn a_blind_lapse_keeps_the_peer_set_aside_and_the_probes_continue() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step_sending(&mut policy, t0, &[silent(a)], true, false);
        let actions = step_sending(
            &mut policy,
            t0 + ms(2000),
            &[lapsed(a, LapseReason::Blind)],
            false,
            false,
        );
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            actions,
            "probe at 2 s, no reinstatement"
        );
        assert!(policy.is_set_aside(&a));
        // The next probe is 4 s after, whatever the judge says in between.
        assert!(step_sending(&mut policy, t0 + ms(5999), &[], false, false).is_empty());
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            step_sending(&mut policy, t0 + ms(6000), &[], false, false)
        );
    }

    #[test]
    fn an_idle_drop_keeps_the_peer_set_aside() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step_sending(&mut policy, t0, &[silent(a)], true, false);
        let actions = step(
            &mut policy,
            t0 + ms(100),
            &[lapsed(a, LapseReason::IdleDrop)],
            false,
            false,
        );
        assert!(actions.is_empty());
        assert!(policy.is_set_aside(&a));
        assert_eq!(1, policy.set_aside_count());
    }

    #[test]
    fn a_set_aside_expires_without_a_cooldown_and_the_probes_stop() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let max = ReturnRelayerSilenceConfig::default().set_aside_max;
        step_sending(&mut policy, t0, &[silent(a)], true, false);
        assert!(policy.is_set_aside(&a));
        let just_before = step_sending(&mut policy, t0 + max - ms(1), &[], false, false);
        assert!(
            just_before.iter().all(|a| matches!(a, SetAsideAction::Probe(_))),
            "{just_before:?}"
        );
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, max)],
            step_sending(&mut policy, t0 + max, &[], false, false),
            "no probe in the step that expires it"
        );
        assert!(step_sending(&mut policy, t0 + max + ms(60_000), &[], false, false).is_empty());
        // No cooldown: if the judge says it is silent again, it is set aside at once.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t0 + max + ms(61_000), &[silent(a)], true, false)
        );
    }

    #[test]
    fn an_answer_wins_over_the_expiry_in_the_same_step() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let max = ReturnRelayerSilenceConfig::default().set_aside_max;
        step(&mut policy, t0, &[silent(a)], true, false);
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, max)],
            without_probes(step(&mut policy, t0 + max, &[], false, true))
        );
    }

    #[test]
    fn a_peer_that_answered_and_is_silent_again_inside_the_cooldown_is_not_set_aside_until_it_ends() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + ms(2000), &[answering(a)], false, true);

        // Silent again 10 s after the answer: inside the cooldown.
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(12_000), &[silent(a)], true, false)
        );
        assert!(!policy.is_set_aside(&a));

        // Still inside it, still silent: nothing.
        assert!(step(&mut policy, t0 + ms(31_000), &[], true, false).is_empty());
        // The cooldown ends 30 s after the answer: set aside without a new BecameSilent.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t0 + ms(32_000), &[], true, false)
        );
        assert!(policy.is_set_aside(&a));
        assert!(
            without_probes(step(&mut policy, t0 + ms(32_250), &[], true, false)).is_empty(),
            "once"
        );
    }

    /// A relayer that answers once in a while must still be set aside: an answer from a peer that is merely
    /// deferred clears the deferral and leaves the end of the cooldown where it was.
    #[test]
    fn a_relayer_that_acks_once_in_a_while_is_set_aside_when_the_cooldown_ends() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let at = |secs: f64| t0 + Duration::from_secs_f64(secs);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, at(0.0), &[silent(a)], true, false)
        );
        // t5: it answers a probe and is reinstated; the cooldown runs to t35.
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, Duration::from_secs(5))],
            step(&mut policy, at(5.0), &[answering(a)], false, true)
        );
        // t7.5: silent again, deferred.
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, at(7.5), &[silent(a)], true, false)
        );
        // t25: one ack lifts the verdict: the deferral goes, the cooldown does not restart.
        assert!(step(&mut policy, at(25.0), &[answering(a)], false, true).is_empty());
        // t27.5: silent again, deferred again (still inside the first cooldown).
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, at(27.5), &[silent(a)], true, false)
        );
        assert!(step(&mut policy, at(34.75), &[], true, false).is_empty());
        // t35: the first cooldown is over and the judge still holds it silent.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, at(35.0), &[], true, false)
        );
    }

    #[test]
    fn a_deferred_peer_whose_verdict_lapsed_is_not_set_aside_when_the_cooldown_ends() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0, &[answering(a)], false, true);
        step(&mut policy, t0 + ms(5000), &[silent(a)], true, false);
        step(
            &mut policy,
            t0 + ms(6000),
            &[lapsed(a, LapseReason::Blind)],
            false,
            false,
        );
        assert!(step(&mut policy, t0 + ms(40_000), &[], true, false).is_empty());
        assert!(!policy.is_set_aside(&a));

        // And one the judge no longer holds at the end of the cooldown, with no event to say so.
        let b = peer();
        step(&mut policy, t0 + ms(41_000), &[silent(b)], true, false);
        step(&mut policy, t0 + ms(42_000), &[answering(b)], false, true);
        step(&mut policy, t0 + ms(45_000), &[silent(b)], true, false);
        assert!(step(&mut policy, t0 + ms(72_000), &[], false, false).is_empty());
        assert!(!policy.is_set_aside(&b));
    }

    #[test]
    fn the_cooldown_boundary_is_exclusive_and_peers_are_independent() {
        let (mut policy, t0, a, b) = (policy(), Instant::now(), peer(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0, &[answering(a)], false, true);
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + COOLDOWN - ms(1), &[silent(a)], true, false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(b)],
            step(&mut policy, t0 + ms(1), &[silent(b)], true, false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            without_probes(step(&mut policy, t0 + COOLDOWN, &[], true, false)),
            "at exactly the cooldown it is over"
        );
    }

    #[test]
    fn a_set_aside_peer_is_probed_after_the_first_back_off_then_at_doubling_intervals_up_to_the_cap() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step_sending(&mut policy, t0, &[silent(a)], true, false)
        );

        assert!(
            step_sending(&mut policy, t0 + ms(1999), &[], true, false).is_empty(),
            "nothing before the first back-off"
        );
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            step_sending(&mut policy, t0 + ms(2000), &[], true, false)
        );
        assert!(
            step_sending(&mut policy, t0 + ms(2250), &[], true, false).is_empty(),
            "one probe when due"
        );

        // The waits after the probes: 4 s, 8 s, 16 s, then the cap of 25 s, which holds.
        let mut at = ms(2000);
        for wait in [4000, 8000, 16_000, 25_000, 25_000] {
            assert!(step_sending(&mut policy, t0 + at + ms(wait - 1), &[], true, false).is_empty());
            at += ms(wait);
            assert_eq!(
                vec![SetAsideAction::Probe(a)],
                step_sending(&mut policy, t0 + at, &[], true, false),
                "wait {wait}"
            );
        }
    }

    #[test]
    fn a_probe_that_could_not_be_sent_is_asked_again_and_the_schedule_does_not_move() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        for tick in 0..4 {
            assert_eq!(
                vec![SetAsideAction::Probe(a)],
                step(&mut policy, t0 + ms(2000 + 250 * tick), &[], true, false),
                "asked again at every step"
            );
        }
        // It goes out one second late; the next wait is the first doubling, counted from then.
        policy.probe_sent(&a, t0 + ms(3000));
        assert!(step(&mut policy, t0 + ms(6999), &[], true, false).is_empty());
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            step(&mut policy, t0 + ms(7000), &[], true, false)
        );
    }

    #[test]
    fn the_probe_schedule_is_cleared_on_reinstatement_and_starts_afresh_on_a_later_set_aside() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step_sending(&mut policy, t0, &[silent(a)], true, false);
        step_sending(&mut policy, t0 + ms(2000), &[], true, false); // probe, next wait 4 s
        step_sending(&mut policy, t0 + ms(3000), &[answering(a)], false, true);
        assert!(
            step_sending(&mut policy, t0 + ms(60_000), &[], false, false).is_empty(),
            "no probes for a peer taken back"
        );

        let t1 = t0 + ms(61_000);
        step_sending(&mut policy, t1, &[silent(a)], true, false);
        assert!(step_sending(&mut policy, t1 + ms(1999), &[], true, false).is_empty());
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            step_sending(&mut policy, t1 + ms(2000), &[], true, false),
            "a fresh 2 s"
        );
    }

    #[test]
    fn probes_of_several_peers_are_independent() {
        let (mut policy, t0, a, b) = (policy(), Instant::now(), peer(), peer());
        step_sending(&mut policy, t0, &[silent(a)], true, false);
        step_sending(&mut policy, t0 + ms(1000), &[silent(b)], true, false);
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            step_sending(&mut policy, t0 + ms(2000), &[], true, false)
        );
        assert_eq!(
            vec![SetAsideAction::Probe(b)],
            step_sending(&mut policy, t0 + ms(3000), &[], true, false)
        );
    }

    // ---- the wiring from judge events to the store, the pings and the Session level ----

    use hopr_api::chain::HoprKeyIdent;
    use hopr_protocol_hopr::SurbStore;

    fn surb_via(first_relayer: HoprKeyIdent, chain_length: u8) -> anyhow::Result<HoprSurb> {
        use hopr_crypto_packet::{HoprSphinxHeaderSpec, sphinx::prelude::SphinxHeaderSpec};

        let mut bytes = vec![0u8; HoprSurb::SIZE];
        let key_id_size = HoprSphinxHeaderSpec::KEY_ID_SIZE.get();
        bytes[..key_id_size].copy_from_slice(first_relayer.as_ref());
        bytes[HoprSurb::SIZE - HoprSphinxHeaderSpec::SURB_RECEIVER_DATA_SIZE] = chain_length;
        let surb = HoprSurb::try_from(bytes.as_slice())?;
        assert_eq!(first_relayer, surb.first_relayer, "fixture: wrong first relayer");
        Ok(surb)
    }

    /// What the network does in one tick. The other peer (the corroborator) sends 10 packets and has them all
    /// acknowledged while `alive`; the first peer is sent `dead_sends` and acknowledges `dead_acks`.
    #[derive(Clone, Copy)]
    struct Traffic {
        alive: bool,
        dead_sends: u64,
        dead_acks: u64,
    }

    /// The first peer is dead, and gets traffic only as the tests say, or from probe pings.
    const WHILE_DEAD: Traffic = Traffic {
        alive: true,
        dead_sends: 10,
        dead_acks: 0,
    };
    /// Nothing is sent to the set-aside peer (its SURBs are refused), the others carry on.
    const SET_ASIDE: Traffic = Traffic {
        alive: true,
        dead_sends: 0,
        dead_acks: 0,
    };
    /// The node is idle: no packets to anybody.
    const IDLE: Traffic = Traffic {
        alive: false,
        dead_sends: 0,
        dead_acks: 0,
    };

    /// The judge and policy driven tick by tick (250 ms) on explicit instants, against a real store.
    struct World {
        step: AckSilenceStep,
        start: Instant,
        elapsed: Duration,
        totals: Vec<(OffchainPublicKey, u64, u64)>,
        ids: HashMap<OffchainPublicKey, HoprKeyIdent>,
        store: MemorySurbStore,
        /// Per pseudonym, the Session's level estimate, as the Session manager keeps it.
        estimators: HashMap<HoprPseudonym, AtomicSurbFlowEstimator>,
        pinger: ProbePinger,
        /// What the manual ping channel received.
        ping_rx: crossfire::AsyncRx<crossfire::mpsc::Array<(OffchainPublicKey, PingQueryReplier)>>,
        /// The peers pinged so far, in order.
        pings: Vec<OffchainPublicKey>,
        /// Whether the pings the channel holds are taken out each tick.
        drain_pings: bool,
        /// How many times the store was told to refuse a peer (and so purged), and when.
        set_asides: usize,
        silenced_at: Vec<Duration>,
        /// The key ids the node can map peers to; a test may take one away or add one later.
        mapping: HashMap<OffchainPublicKey, HoprKeyIdent>,
        silenced_ids: SilencedIds,
        probes_sent: usize,
        reinstates: Vec<ReinstateReason>,
        lapses: Vec<LapseReason>,
        /// Distinguishes the SURBs `fill` stores.
        surb_seq: u8,
    }

    impl World {
        fn new(cfg: ReturnRelayerSilenceConfig) -> Self {
            Self::with_ping_channel(cfg, 16, true)
        }

        fn with_ping_channel(cfg: ReturnRelayerSilenceConfig, capacity: usize, drain_pings: bool) -> Self {
            let totals: Vec<_> = (0..2).map(|_| (peer(), 0, 0)).collect();
            let ids: HashMap<OffchainPublicKey, HoprKeyIdent> = totals
                .iter()
                .enumerate()
                .map(|(i, (peer, ..))| (*peer, HoprKeyIdent::from(i as u32 + 1)))
                .collect();
            let (ping_tx, ping_rx) = crossfire::mpsc::bounded_async::<(OffchainPublicKey, PingQueryReplier)>(capacity);
            let mut world = Self {
                pinger: ProbePinger::new(ping_tx, Duration::from_secs(3)),
                ping_rx,
                pings: Vec::new(),
                drain_pings,
                step: AckSilenceStep::new(cfg),
                start: Instant::now(),
                elapsed: Duration::ZERO,
                totals,
                mapping: ids.clone(),
                ids,
                store: MemorySurbStore::default(),
                estimators: HashMap::new(),
                set_asides: 0,
                silenced_at: Vec::new(),
                silenced_ids: SilencedIds::default(),
                probes_sent: 0,
                reinstates: Vec::new(),
                lapses: Vec::new(),
                surb_seq: 0,
            };
            // Stock for the dead relayer to be set aside from: two SURBs through it and two through the healthy one.
            world.fill(HoprPseudonym::random(), 2, 2).expect("fixture");
            world
        }

        fn dead(&self) -> OffchainPublicKey {
            self.totals[0].0
        }

        fn dead_id(&self) -> HoprKeyIdent {
            self.ids[&self.totals[0].0]
        }

        fn alive_id(&self) -> HoprKeyIdent {
            self.ids[&self.totals[1].0]
        }

        /// Stores SURBs for a Session: `via_dead` through the first peer, `via_alive` through the other.
        fn fill(&mut self, pseudonym: HoprPseudonym, via_dead: usize, via_alive: usize) -> anyhow::Result<()> {
            let (dead, alive) = (self.dead_id(), self.alive_id());
            self.store.admit(&pseudonym, 1000);
            let first = self.surb_seq;
            self.surb_seq += (via_dead + via_alive) as u8;
            let batch = (0..via_dead + via_alive)
                .map(|n| {
                    Ok((
                        [first + n as u8 + 1; 8],
                        surb_via(if n < via_dead { dead } else { alive }, 2)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            self.estimators
                .entry(pseudonym)
                .or_default()
                .produced
                .fetch_add(batch.len() as u64, Ordering::Relaxed);
            self.store.insert_surbs(pseudonym, batch);
            Ok(())
        }

        /// One tick. Applies the actions with the booking the Session manager does, and the ping sink of the
        /// node: a ping that goes out is one more packet sent to the peer, seen at the next tick.
        async fn tick(&mut self, traffic: Traffic) -> (Vec<AckSilenceEvent>, Vec<SetAsideAction>) {
            self.elapsed += ms(250);
            if traffic.alive {
                self.totals[1].1 += 10;
                self.totals[1].2 += 10;
            }
            self.totals[0].1 += traffic.dead_sends;
            self.totals[0].2 += traffic.dead_acks;

            let now = self.start + self.elapsed;
            let (events, actions) = self.step.tick(now, self.totals.clone());
            let (ids, estimators) = (self.mapping.clone(), self.estimators.clone());
            let answering = self.step.answering_peers();
            let pinger = &mut self.pinger;
            let applied = apply_actions(
                &actions,
                now,
                &self.store,
                |peer| ids.get(peer).copied(),
                &answering,
                &mut self.silenced_ids,
                |pseudonym, count| {
                    estimators.get(pseudonym).is_some_and(|e| {
                        e.evicted.fetch_add(count, Ordering::Relaxed);
                        true
                    })
                },
                |peer| pinger.send(peer, now),
            )
            .await;
            self.step.applied(&applied, now);
            self.probes_sent += applied.probed.len();
            self.pinger.poll(now);
            // The pings are packets sent to the peer.
            for peer in &applied.probed {
                let i = self.totals.iter().position(|(p, ..)| p == peer).expect("a known peer");
                self.totals[i].1 += 1;
            }
            if self.drain_pings {
                while let Ok((peer, _replier)) = self.ping_rx.try_recv() {
                    self.pings.push(peer);
                }
            }

            self.set_asides += applied.silenced.len();
            self.silenced_at.extend(applied.silenced.iter().map(|_| self.elapsed));
            self.reinstates.extend(actions.iter().filter_map(|a| match a {
                SetAsideAction::Reinstate { reason, .. } => Some(*reason),
                _ => None,
            }));
            self.lapses.extend(events.iter().filter_map(|e| match e {
                AckSilenceEvent::VerdictLapsed { reason, .. } => Some(*reason),
                _ => None,
            }));
            (events, actions)
        }

        async fn run_until_set_aside(&mut self) -> anyhow::Result<()> {
            for _ in 0..40 {
                self.tick(WHILE_DEAD).await;
                if self.set_asides > 0 {
                    return Ok(());
                }
            }
            anyhow::bail!("the peer was never set aside")
        }

        /// `SurbFlowEstimator::saturating_diff`, which the session crate does not export: produced and given
        /// back, less consumed and evicted.
        fn level(&self, pseudonym: &HoprPseudonym) -> u64 {
            let e = &self.estimators[pseudonym];
            let load = |counter: &std::sync::Arc<std::sync::atomic::AtomicU64>| counter.load(Ordering::Relaxed);
            (load(&e.produced) + load(&e.refunded))
                .saturating_sub(load(&e.consumed))
                .saturating_sub(load(&e.evicted))
        }

        fn held(&self, pseudonym: &HoprPseudonym) -> u64 {
            self.store
                .tier_lens(pseudonym)
                .map(|(s, p)| (s + p) as u64)
                .unwrap_or(0)
        }
    }

    #[tokio::test]
    async fn a_silent_relayer_is_purged_and_booked_and_the_level_matches_the_store() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let (a, b, unknown) = (
            HoprPseudonym::random(),
            HoprPseudonym::random(),
            HoprPseudonym::random(),
        );
        world.fill(a, 5, 3)?;
        world.fill(b, 2, 0)?;
        // A pseudonym the store holds SURBs for and no Session knows.
        world.store.admit(&unknown, 100);
        // It holds a SURB through the healthy relayer as well, so that the purge of the dead one is corroborated
        // there, and the booking finds no Session to book it against.
        world.store.insert_surbs(
            unknown,
            vec![
                ([9u8; 8], surb_via(world.dead_id(), 2)?),
                ([10u8; 8], surb_via(world.alive_id(), 2)?),
            ],
        );

        world.run_until_set_aside().await?;
        assert!(world.store.is_relayer_silenced(&world.dead_id()));
        assert_eq!(3, world.held(&a));
        // The ring of `b` holds SURBs through the dead relayer only: nobody there answers, so it is not purged
        // (before the common-mode guard it was). Its SURBs are refused when they come up, not removed.
        assert_eq!(2, world.held(&b));
        assert_eq!(
            world.held(&a),
            world.level(&a),
            "the level the Session reports is what the store holds"
        );
        assert_eq!(world.held(&b), world.level(&b));
        // The purge is booked once: the tally holds nothing for the pops to book again.
        assert_eq!(0, world.store.take_discarded_surbs(&a).total());
        assert_eq!(0, world.store.take_discarded_surbs(&b).total());

        // A SURB arriving later is refused at pop and booked through the tally, as in step 0.
        let (dead, alive) = (world.dead_id(), world.alive_id());
        world.store.insert_surbs(
            a,
            vec![([50u8; 8], surb_via(dead, 2)?), ([51u8; 8], surb_via(alive, 2)?)],
        );
        world.estimators[&a].produced.fetch_add(2, Ordering::Relaxed);
        let found = world
            .store
            .find_surb(SurbMatcher::Pseudonym(a))
            .context("a live SURB remains")?;
        world.estimators[&a].consumed.fetch_add(1, Ordering::Relaxed);
        let tally = world.store.take_discarded_surbs(&a).total() as u64;
        world.estimators[&a].evicted.fetch_add(tally, Ordering::Relaxed);
        assert_eq!(world.held(&a), world.level(&a));
        drop(found);
        Ok(())
    }

    #[tokio::test]
    async fn the_session_level_falls_by_exactly_the_purged_count() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 7, 4)?;
        assert_eq!(11, world.level(&pseudonym));
        assert_eq!(world.held(&pseudonym), world.level(&pseudonym));

        world.run_until_set_aside().await?;
        assert_eq!(4, world.level(&pseudonym), "11 produced, 7 purged and booked");
        assert_eq!(world.held(&pseudonym), world.level(&pseudonym));
        assert_eq!(7, world.estimators[&pseudonym].evicted.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn an_answering_relayer_is_reinstated_and_stays_unusable_while_its_channel_is_closed() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let dead_id = world.dead_id();
        world.run_until_set_aside().await?;
        world.store.invalidate_relayer(&dead_id);

        let (_, actions) = world
            .tick(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await;
        assert!(matches!(
            actions.as_slice(),
            [SetAsideAction::Reinstate {
                reason: ReinstateReason::Answered,
                ..
            }]
        ));
        assert!(!world.store.is_relayer_silenced(&dead_id));
        assert!(
            world.store.is_relayer_invalidated(&dead_id),
            "the closed channel stays closed"
        );
        Ok(())
    }

    /// The ping's own acknowledgment is the only signal: after the set-aside nothing is sent to the peer but the
    /// probe, and one acknowledgment of that one packet reinstates it.
    #[tokio::test]
    async fn a_set_aside_peer_is_pinged_and_the_acknowledgment_of_the_ping_alone_reinstates_it() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;
        let sent_when_set_aside = world.totals[0].1;

        // 2 s of 250 ms ticks: no ping until the first back-off is over.
        for _ in 0..7 {
            world.tick(SET_ASIDE).await;
            assert!(world.pings.is_empty());
        }
        world.tick(SET_ASIDE).await;
        assert_eq!(vec![dead], world.pings, "one ping, for the right peer, at 2 s");
        assert_eq!(
            sent_when_set_aside + 1,
            world.totals[0].1,
            "and that is the only packet sent to it since"
        );
        assert!(world.store.is_relayer_silenced(&dead_id));
        assert_eq!(1, world.pinger.pending());

        // The ping is seen as sent; nobody acknowledges it yet.
        world.tick(SET_ASIDE).await;
        assert!(world.reinstates.is_empty() && world.store.is_relayer_silenced(&dead_id));
        // The peer acknowledges exactly that one packet.
        let (_, actions) = world
            .tick(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await;
        assert_eq!(
            1,
            actions
                .iter()
                .filter(|a| matches!(a, SetAsideAction::Reinstate { .. }))
                .count(),
            "one action, though the judge reports the answer twice"
        );
        assert_eq!(vec![ReinstateReason::Answered], world.reinstates);
        assert!(!world.store.is_relayer_silenced(&dead_id));
        Ok(())
    }

    /// An idle node goes blind every few seconds. The verdict lapses; the set-aside does not, and the pings go on.
    #[tokio::test]
    async fn a_blind_node_keeps_the_relayer_set_aside_and_the_purge_is_booked_once() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let (dead, dead_id) = (world.dead(), world.dead_id());
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 6, 2)?;
        world.run_until_set_aside().await?;
        let booked = world.estimators[&pseudonym].evicted.load(Ordering::Relaxed);
        assert_eq!(6, booked);

        // The node goes idle: nobody is heard for the silence time, the verdict lapses.
        for _ in 0..24 {
            world.tick(IDLE).await;
        }
        assert_eq!(vec![LapseReason::Blind], world.lapses);
        assert!(world.reinstates.is_empty(), "a lapse reinstates nobody");
        assert!(world.store.is_relayer_silenced(&dead_id));
        assert!(world.step.policy().is_some_and(|p| p.is_set_aside(&dead)));
        assert!(world.pings.len() >= 2, "the pings go on: {:?}", world.pings.len());

        // Traffic to the others resumes. The relayer stays set aside once; the pass the store repeats as soon as a
        // witness is back (the one-second rule of the new-witness retry) purges the SURB through it that arrived
        // meanwhile and books it, instead of its being refused and booked at pop as before the repeated pass.
        world.store.insert_surbs(
            pseudonym,
            vec![
                ([60u8; 8], surb_via(dead_id, 2)?),
                ([61u8; 8], surb_via(world.alive_id(), 2)?),
            ],
        );
        for _ in 0..16 {
            world.tick(SET_ASIDE).await;
        }
        assert_eq!(1, world.set_asides, "set aside once, for the whole run");
        assert!(world.reinstates.is_empty());
        assert!(world.store.is_relayer_silenced(&dead_id));
        assert_eq!(
            booked + 1,
            world.estimators[&pseudonym].evicted.load(Ordering::Relaxed),
            "the SURB that arrived is purged and booked once, by the repeated pass"
        );
        // Three SURBs through the other relayer are left; the dead relayer's is gone.
        for _ in 0..3 {
            let found = world
                .store
                .find_surb(SurbMatcher::Pseudonym(pseudonym))
                .context("a live SURB")?;
            assert_eq!(
                world.alive_id(),
                found.surb.first_relayer,
                "the dead relayer's SURB is never handed out"
            );
        }
        assert_eq!(
            0,
            world.store.take_discarded_surbs(&pseudonym).total(),
            "nothing to book at pop"
        );

        // The ack of a ping reinstates it.
        let (_, actions) = world
            .tick(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await;
        assert!(actions.iter().any(|a| matches!(
            a,
            SetAsideAction::Reinstate {
                reason: ReinstateReason::Answered,
                ..
            }
        )));
        assert!(!world.store.is_relayer_silenced(&dead_id));
        Ok(())
    }

    /// With no probe able to go out the peer's totals stand still for longer than the idle retention. The judge
    /// does not drop a set-aside peer, so a late answer is still seen at the tick it arrives.
    #[tokio::test]
    async fn a_set_aside_peer_is_not_dropped_as_idle_and_its_late_answer_is_seen() -> anyhow::Result<()> {
        // A channel of one that nobody empties: the first ping fills it, the later ones cannot be sent.
        let mut world = World::with_ping_channel(ReturnRelayerSilenceConfig::default(), 1, false);
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;

        for _ in 0..400 {
            world.tick(IDLE).await;
        }
        assert_eq!(1, world.probes_sent, "only the first ping could go out");
        assert!(
            world.lapses.iter().all(|r| *r == LapseReason::Blind),
            "{:?}",
            world.lapses
        );
        assert_eq!(
            1,
            world.step.judge().tracked_peers(),
            "after 100 s of idle the other peer was dropped, and the set-aside one was not"
        );
        assert!(world.step.policy().is_some_and(|p| p.is_set_aside(&dead)));

        // Now the channel is emptied: the probe that was asked for at every tick goes out at the very next.
        assert!(world.ping_rx.try_recv().is_ok());
        let before = world.totals[0].1;
        world.tick(IDLE).await;
        assert_eq!(
            before + 1,
            world.totals[0].1,
            "the retry is not delayed by the failed attempts"
        );

        // Its answer, arriving alone after 100 s, is noticed on the spot.
        let (_, actions) = world.tick(Traffic { dead_acks: 1, ..IDLE }).await;
        assert!(actions.iter().any(|a| matches!(
            a,
            SetAsideAction::Reinstate {
                reason: ReinstateReason::Answered,
                ..
            }
        )));
        assert!(!world.store.is_relayer_silenced(&dead_id));
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_set_aside_is_reinstated_and_the_peer_is_judged_afresh() -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside_max: Duration::from_secs(20),
            ..Default::default()
        };
        let mut world = World::new(cfg);
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;

        for _ in 0..79 {
            world.tick(SET_ASIDE).await;
        }
        assert!(world.reinstates.is_empty() && world.store.is_relayer_silenced(&dead_id));
        world.tick(SET_ASIDE).await;
        assert_eq!(vec![ReinstateReason::Expired], world.reinstates);
        assert!(!world.store.is_relayer_silenced(&dead_id));
        assert!(world.step.policy().is_some_and(|p| !p.is_set_aside(&dead)));

        // Still dead, and it gets traffic again: a fresh silence sets it aside once more (the first one purged the
        // stock through it, and a relayer with no stock is not set aside, so some arrives).
        world.fill(HoprPseudonym::random(), 2, 2)?;
        let mut set_aside_again = false;
        for _ in 0..40 {
            let (_, actions) = world.tick(WHILE_DEAD).await;
            set_aside_again |= actions.iter().any(|a| matches!(a, SetAsideAction::SetAside(_)));
        }
        assert!(
            set_aside_again,
            "the expired verdict does not stand in the way of a new one"
        );
        assert_eq!(2, world.set_asides);
        Ok(())
    }

    #[tokio::test]
    async fn without_set_aside_the_judge_runs_and_nothing_is_touched() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: false,
            ..Default::default()
        });
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 4, 1)?;
        let mut verdicts = 0;
        for _ in 0..40 {
            let (events, actions) = world.tick(WHILE_DEAD).await;
            assert!(actions.is_empty());
            verdicts += events
                .iter()
                .filter(|e| matches!(e, AckSilenceEvent::BecameSilent { .. }))
                .count();
        }
        assert_eq!(1, verdicts, "the verdict is still reached");
        assert_eq!(0, world.store.silenced_relayer_count());
        assert_eq!(5, world.held(&pseudonym));
        assert!(world.pings.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_full_ping_channel_skips_the_probe_without_blocking() {
        let (tx, _rx) = crossfire::mpsc::bounded_async::<(OffchainPublicKey, PingQueryReplier)>(1);
        let mut pinger = ProbePinger::new(tx, Duration::from_secs(3));
        let (now, a) = (Instant::now(), peer());
        assert!(pinger.send(&a, now));
        assert!(!pinger.send(&a, now), "the channel holds one request");
        assert_eq!(1, pinger.pending());
        pinger.poll(now + Duration::from_secs(7));
        assert_eq!(
            0,
            pinger.pending(),
            "an unanswered request is forgotten after twice the timeout"
        );
    }

    // ---- the escalation of expiries ----

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Every expiry without an answer doubles the next set-aside, up to eight times `set_aside_max` (600 s).
    #[test]
    fn each_expiry_without_an_answer_doubles_the_next_set_aside_up_to_eight_times() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t0, &[silent(a)], true, false)
        );
        let mut at = t0;
        for lifetime in [600, 1200, 2400, 4800, 4800, 4800] {
            assert!(
                without_probes(step(&mut policy, at + secs(lifetime) - ms(1), &[], false, false)).is_empty(),
                "set aside for {lifetime} s"
            );
            assert_eq!(
                vec![reinstated(a, ReinstateReason::Expired, secs(lifetime))],
                without_probes(step(&mut policy, at + secs(lifetime), &[], false, false))
            );
            // Still dead, and judged again a second later.
            at = at + secs(lifetime) + secs(1);
            assert_eq!(
                vec![SetAsideAction::SetAside(a)],
                step(&mut policy, at, &[silent(a)], true, false)
            );
        }
    }

    #[test]
    fn an_answer_resets_the_escalation() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + secs(600), &[], false, false); // expires, next lasts 1200 s
        let t1 = t0 + secs(601);
        step(&mut policy, t1, &[silent(a)], true, false);
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, secs(10))],
            without_probes(step(&mut policy, t1 + secs(10), &[answering(a)], false, true))
        );
        // Past the cooldown it is set aside again, for the base lifetime.
        let t2 = t1 + secs(100);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t2, &[silent(a)], true, false)
        );
        assert!(without_probes(step(&mut policy, t2 + secs(599), &[], false, false)).is_empty());
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, secs(600))],
            without_probes(step(&mut policy, t2 + secs(600), &[], false, false))
        );
    }

    /// The escalation of a peer that was not set aside again within twice its lifetime after an expiry is forgotten:
    /// the memory is bounded by the peers that keep coming back.
    #[test]
    fn the_escalation_of_a_peer_that_does_not_come_back_is_forgotten() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + secs(600), &[], false, false); // expires; the next would last 1200 s
        assert_eq!(1, policy.escalation.len());
        step(&mut policy, t0 + secs(600 + 2399), &[], false, false);
        assert_eq!(
            1,
            policy.escalation.len(),
            "kept for twice the lifetime that would have followed"
        );
        step(&mut policy, t0 + secs(600 + 2400), &[], false, false);
        assert_eq!(0, policy.escalation.len());

        let t1 = t0 + secs(600 + 2401);
        step(&mut policy, t1, &[silent(a)], true, false);
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, secs(600))],
            without_probes(step(&mut policy, t1 + secs(600), &[], false, false)),
            "back to the base lifetime"
        );
    }

    /// A peer the store was not told about (no key id yet) is asked for at every step, probed only once the store
    /// refuses it.
    #[test]
    fn a_set_aside_the_store_has_not_heard_of_is_asked_again_and_not_probed() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let mut ask = |at: Instant| {
            policy.step(
                at,
                &if at == t0 { vec![silent(a)] } else { vec![] },
                |_| true,
                |_| false,
            )
        };
        assert_eq!(vec![SetAsideAction::SetAside(a)], ask(t0));
        for k in 1..6 {
            assert_eq!(
                vec![SetAsideAction::SetAside(a)],
                ask(t0 + ms(2500 * k)),
                "no probe, asked again"
            );
        }
    }

    /// The clocks start when the store is told, not when the peer is judged: a peer confirmed 15 s late gets its first
    /// probe `probe_backoff_initial` (2 s) after the confirmation, and its full lifetime (600 s) from then.
    #[test]
    fn a_late_confirmation_starts_the_probe_schedule_and_the_lifetime() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let t1 = t0 + secs(15);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t1, &[], |_| true, |_| false)
        );
        policy.silenced(&a, t1);
        assert!(policy.step(t1 + ms(1999), &[], |_| true, |_| false).is_empty());
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            policy.step(t1 + ms(2000), &[], |_| true, |_| false),
            "exactly the first back-off after the confirmation"
        );
        // A second confirmation changes nothing.
        policy.silenced(&a, t1 + secs(100));
        // The lifetime is measured from the confirmation: not expired 600 s after the verdict ...
        assert!(without_probes(policy.step(t0 + secs(600), &[], |_| true, |_| false)).is_empty());
        // ... but 600 s after the confirmation.
        assert!(without_probes(policy.step(t1 + secs(600) - ms(1), &[], |_| true, |_| false)).is_empty());
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, secs(600))],
            without_probes(policy.step(t1 + secs(600), &[], |_| true, |_| false))
        );
    }

    /// A set-aside the store never heard of (no key id for its whole life) is dropped after `set_aside_max` without
    /// a reinstatement, an escalation or a cooldown.
    #[test]
    fn an_unconfirmed_set_aside_is_dropped_silently_after_set_aside_max() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(599), &[], |_| true, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::Dropped(a)],
            policy.step(t0 + secs(600), &[], |_| true, |_| false)
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty(), "no escalation");
        // No cooldown either: judged silent again, it is set aside at once, for the base lifetime.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(601), &[silent(a)], |_| true, |_| false)
        );
    }

    #[test]
    fn an_answer_from_a_peer_that_was_never_confirmed_just_drops_it() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        assert!(
            policy
                .step(t0 + secs(5), &[answering(a)], |_| false, |_| true)
                .is_empty(),
            "nothing to reinstate"
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty());
        // No cooldown: the next verdict sets it aside at once.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(6), &[silent(a)], |_| true, |_| false)
        );
    }

    /// The missing key id is logged once, then at most once a minute while it stays missing.
    #[test]
    fn a_missing_key_id_is_logged_once_and_then_once_a_minute() {
        let (mut ids, t0, a, b) = (SilencedIds::default(), Instant::now(), peer(), peer());
        assert!(ids.should_log_unresolved(&a, t0));
        assert!(ids.should_log_unresolved(&b, t0 + ms(10)), "per peer");
        for k in 1..240 {
            assert!(
                !ids.should_log_unresolved(&a, t0 + ms(250 * k)),
                "every 250 ms retry up to 60 s is silent"
            );
        }
        assert!(ids.should_log_unresolved(&a, t0 + secs(60)));
        assert!(!ids.should_log_unresolved(&a, t0 + secs(60) + ms(250)));
        // Peers not asked about for two intervals are forgotten.
        assert!(ids.should_log_unresolved(&a, t0 + secs(300)));
        assert_eq!(1, ids.unresolved_logged.len());
    }

    // ---- the task: key ids, panics, the blocking pool ----

    /// A store whose set-aside pass panics.
    #[cfg(panic = "unwind")]
    #[derive(Clone)]
    struct PanickingPurge(MemorySurbStore);

    #[cfg(panic = "unwind")]
    impl SurbStore for PanickingPurge {
        fn find_surb(&self, matcher: SurbMatcher) -> Option<hopr_protocol_hopr::FoundSurb> {
            self.0.find_surb(matcher)
        }

        fn insert_surbs(
            &self,
            pseudonym: HoprPseudonym,
            surbs: Vec<(hopr_api::types::internal::prelude::HoprSurbId, HoprSurb)>,
        ) -> hopr_protocol_hopr::SurbInsertOutcome {
            self.0.insert_surbs(pseudonym, surbs)
        }

        fn insert_reply_opener(
            &self,
            sender_id: hopr_api::types::internal::prelude::HoprSenderId,
            opener: hopr_crypto_packet::prelude::ReplyOpener,
        ) {
            self.0.insert_reply_opener(sender_id, opener)
        }

        fn find_reply_opener(
            &self,
            sender_id: &hopr_api::types::internal::prelude::HoprSenderId,
        ) -> Option<hopr_crypto_packet::prelude::ReplyOpener> {
            self.0.find_reply_opener(sender_id)
        }

        fn remove_reply_opener(&self, sender_id: &hopr_api::types::internal::prelude::HoprSenderId) {
            self.0.remove_reply_opener(sender_id)
        }

        fn set_aside_relayer(&self, _relayer: &HoprKeyIdent, _answering: &HashSet<HoprKeyIdent>) -> SetAsideOutcome {
            panic!("the pass fails")
        }

        fn unsilence_relayer(&self, relayer: &HoprKeyIdent) {
            self.0.unsilence_relayer(relayer)
        }
    }

    /// Where panics unwind (the test profile; `dev`, `candidate` and `release` abort instead, so this is no claim about
    /// a node), a panic in the pass does not reach the caller: nothing is booked, and the relayer is not marked (the
    /// mark is the last thing the pass does; before the common-mode guard it preceded the pool's queue, so this test
    /// used to expect the relayer to stay silenced). The policy keeps asking at every step. It is compiled only where
    /// panics unwind, because the nightly test job builds the tests with `-Z panic-abort-tests`.
    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn a_pass_that_unwinds_is_caught_and_leaves_the_relayer_unmarked_and_asked_for_again() {
        let (a, relayer) = (peer(), HoprKeyIdent::from(7u32));
        let store = PanickingPurge(MemorySurbStore::default());
        let mut ids = SilencedIds::default();
        let applied = apply_actions(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |_| Some(relayer),
            &HashSet::new(),
            &mut ids,
            |_, _| panic!("nothing to book"),
            |_| false,
        )
        .await;
        assert_eq!(Applied::default(), applied, "neither silenced nor uncorroborated");
        assert!(!store.0.is_relayer_silenced(&relayer));
        assert_eq!(None, ids.get(&a));

        // The policy, told nothing, asks again at the next step.
        let (mut policy, t0) = (policy(), Instant::now());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + ms(250), &[], |_| true, |_| false)
        );
    }

    /// The relayer is not refused while the pass runs, and is marked by it: a relayer that is not corroborated must
    /// not be refused, not even for a moment. (Before the common-mode guard the mark preceded the pool's queue.)
    #[tokio::test]
    async fn the_relayer_is_marked_by_the_pass_and_not_before() -> anyhow::Result<()> {
        let (a, b) = (peer(), peer());
        let (relayer, other, pseudonym) = (
            HoprKeyIdent::from(7u32),
            HoprKeyIdent::from(8u32),
            HoprPseudonym::random(),
        );
        let store = MemorySurbStore::default();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![([1u8; 8], surb_via(relayer, 2)?), ([2u8; 8], surb_via(other, 2)?)],
        );
        let refused_when_queued = std::sync::atomic::AtomicBool::new(true);
        let mut ids = SilencedIds::default();
        let applied = apply_actions_with(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |p| Some(if *p == a { relayer } else { other }),
            &HashSet::from([b]),
            &mut ids,
            |_, _| true,
            &mut |_| false,
            |store: MemorySurbStore, relayer, answering| {
                refused_when_queued.store(store.is_relayer_silenced(&relayer), Ordering::Relaxed);
                async move { Offloaded::Done(store.set_aside_relayer(&relayer, &answering)) }
            },
        )
        .await;
        assert!(!refused_when_queued.load(Ordering::Relaxed));
        assert_eq!(vec![a], applied.silenced);
        assert!(store.is_relayer_silenced(&relayer));
        Ok(())
    }

    /// The pool refusing the task (`QueueFull`, which `HOPR_CPU_TASK_QUEUE_LIMIT` sets up process-wide and cannot be
    /// provoked from one test) is stood in for by an offload that refuses: the purge then runs inline, and is booked.
    #[tokio::test]
    async fn a_refusing_pool_gets_the_purge_run_inline() -> anyhow::Result<()> {
        let (a, relayer, pseudonym) = (peer(), HoprKeyIdent::from(7u32), HoprPseudonym::random());
        let store = MemorySurbStore::default();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(relayer, 2)?),
                ([2u8; 8], surb_via(HoprKeyIdent::from(8u32), 2)?),
            ],
        );
        let booked = std::sync::Mutex::new(Vec::new());
        let mut ids = SilencedIds::default();
        let b = peer();
        let applied = apply_actions_with(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |p| Some(if *p == a { relayer } else { HoprKeyIdent::from(8u32) }),
            &HashSet::from([b]),
            &mut ids,
            |pseudonym, count| {
                booked.lock().expect("lock").push((*pseudonym, count));
                true
            },
            &mut |_| false,
            |_, _, _| async { Offloaded::Refused("queue full".into()) },
        )
        .await;
        assert_eq!(vec![a], applied.silenced);
        assert_eq!(vec![(pseudonym, 1)], *booked.lock().expect("lock"));
        assert_eq!(Some((0, 1)), store.tier_lens(&pseudonym));
        Ok(())
    }

    /// No key id when the peer is judged silent: it stays set aside in the policy, which asks again at every tick,
    /// and it is silenced once the mapping appears, with the purge booked then. Its reinstatement un-silences by
    /// the id taken at that time, though the mapping is gone by then.
    #[tokio::test]
    async fn a_relayer_without_a_key_id_is_silenced_when_the_mapping_appears_and_reinstated_by_the_carried_id()
    -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let (dead, dead_id) = (world.dead(), world.dead_id());
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 5, 2)?;
        world.mapping.remove(&dead);

        for _ in 0..40 {
            world.tick(WHILE_DEAD).await;
            if world.step.policy().is_some_and(|p| p.is_set_aside(&dead)) {
                break;
            }
        }
        assert!(world.step.policy().is_some_and(|p| p.is_set_aside(&dead)));
        // Asked again for many ticks, the store is not told, nothing is purged or probed.
        for _ in 0..16 {
            world.tick(SET_ASIDE).await;
        }
        assert!(!world.store.is_relayer_silenced(&dead_id));
        assert_eq!((0, 7), (world.set_asides, world.held(&pseudonym) as usize));
        assert!(world.pings.is_empty());

        world.mapping.insert(dead, dead_id);
        world.tick(SET_ASIDE).await;
        assert!(world.store.is_relayer_silenced(&dead_id));
        assert_eq!(1, world.set_asides);
        assert_eq!(2, world.level(&pseudonym), "the purge of 5 is booked now");

        // The mapping is gone when the peer answers; the store is un-silenced all the same.
        world.mapping.clear();
        world
            .tick(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await;
        assert_eq!(vec![ReinstateReason::Answered], world.reinstates);
        assert!(!world.store.is_relayer_silenced(&dead_id));
        assert!(world.silenced_ids.is_empty());
        Ok(())
    }

    /// A peer with no key id for its whole life is dropped after `set_aside_max`, nothing is touched in the store, and
    /// the judge judges the peer afresh: a peer that is still dead and still gets traffic is set aside again.
    #[tokio::test]
    async fn a_set_aside_without_a_key_id_for_its_whole_life_is_dropped_and_the_peer_judged_afresh()
    -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside_max: Duration::from_secs(30),
            ..Default::default()
        };
        let mut world = World::new(cfg);
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.mapping.remove(&dead);
        let mut first = None;
        for _ in 0..40 {
            world.tick(WHILE_DEAD).await;
            if world.step.policy().is_some_and(|p| p.is_set_aside(&dead)) {
                first = Some(world.elapsed);
                break;
            }
        }
        let first = first.context("the peer was judged silent")?;
        // Still sent to, and dead, the whole time: the verdict stands, the store is never told.
        let mut dropped_at = None;
        for _ in 0..200 {
            let (_, actions) = world.tick(WHILE_DEAD).await;
            if actions.iter().any(|a| matches!(a, SetAsideAction::Dropped(_))) {
                dropped_at = Some(world.elapsed);
                break;
            }
        }
        assert_eq!(
            Some(first + secs(30)),
            dropped_at,
            "dropped exactly `set_aside_max` after the policy set the peer aside"
        );
        assert!(!world.store.is_relayer_silenced(&dead_id));
        assert!(world.reinstates.is_empty() && world.set_asides == 0);
        assert!(!world.step.judge().is_silent(&dead), "the judge forgot the verdict");

        // Judged afresh, it is set aside again (after the 2.5 s the judge takes with a fresh gap).
        let mut again = false;
        for _ in 0..40 {
            world.tick(WHILE_DEAD).await;
            again |= world.step.policy().is_some_and(|p| p.is_set_aside(&dead));
        }
        assert!(again);
        Ok(())
    }

    /// The verdict lapsed (the node went blind) before the ping was acknowledged: the answer is seen by
    /// `answered_now`, with no `AnsweringAgain` to go with it.
    #[tokio::test]
    async fn a_ping_acknowledged_after_the_verdict_lapsed_reinstates_through_answered_now() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;
        for _ in 0..16 {
            world.tick(IDLE).await;
        }
        assert_eq!(vec![LapseReason::Blind], world.lapses);
        assert!(!world.step.judge().is_silent(&dead), "no verdict stands");
        assert!(!world.pings.is_empty());

        let (events, actions) = world.tick(Traffic { dead_acks: 1, ..IDLE }).await;
        assert!(world.step.judge().answered_now(&dead));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AckSilenceEvent::AnsweringAgain { .. }))
        );
        assert_eq!(
            1,
            actions
                .iter()
                .filter(|a| matches!(
                    a,
                    SetAsideAction::Reinstate {
                        reason: ReinstateReason::Answered,
                        ..
                    }
                ))
                .count()
        );
        assert!(!world.store.is_relayer_silenced(&dead_id));
        Ok(())
    }

    /// A relayer whose link stalls for 4 s out of every 5: from `5k + 1` s to `5k + 5` s no acknowledgment comes
    /// through, those of the packets sent meanwhile are held, and all of them arrive when the link is back, for the
    /// one second until the next stall. It gets 7 packets per second (2, 2, 2, 1 in a second's four ticks) whether
    /// or not it is set aside, and a probe ping is such a packet as well. The other peer is healthy.
    struct Flapping {
        /// Packets sent and not acknowledged yet.
        waiting: u64,
        sent_at_tick: usize,
    }

    impl Flapping {
        fn new() -> Self {
            Self {
                waiting: 0,
                sent_at_tick: 0,
            }
        }

        async fn tick(&mut self, world: &mut World) -> (Vec<AckSilenceEvent>, Vec<SetAsideAction>) {
            let at = world.elapsed + ms(250);
            let link_up = at.as_millis() % 5000 < 1000;
            let sends = [2, 2, 2, 1][self.sent_at_tick % 4];
            self.sent_at_tick += 1;
            self.waiting += sends;
            let acks = if link_up { std::mem::take(&mut self.waiting) } else { 0 };

            let probes_before = world.probes_sent;
            let result = world
                .tick(Traffic {
                    alive: true,
                    dead_sends: sends,
                    dead_acks: acks,
                })
                .await;
            // A probe is one more packet that waits like the others, or is acknowledged with the next ones.
            self.waiting += (world.probes_sent - probes_before) as u64;
            result
        }
    }

    /// One purge per cooldown period, not one per stall.
    ///
    /// The tick-by-tick expectation (ticks of 250 ms): in the stall from `5k + 1` s no acknowledgment comes, so
    /// from the first tick after it (`5k + 1.25` s) the gap is armed. The cycle before the first has no stall
    /// behind it, so every stall is judged alike: the gap holds 16 packets by about `5k + 3.5` s, the load and
    /// 2 s of corroborated time are there at `5k + 3.75` s (see the run), the verdict stands until the link is back
    /// at `5k + 5` s, the very tick at which the held acknowledgments arrive.
    ///
    /// The first verdict, at 3.75 s, sets the peer aside and purges it (purge 1); the acknowledgments at 5 s
    /// reinstate it through `answered_now`, which starts a 30 s cooldown, to 35 s. The verdicts of the cycles in
    /// between (8.75 s, 13.75 s, ... 33.75 s) are deferred, and each answer clears the deferral. The answer at 35 s
    /// is the tick the cooldown ends: it clears the deferral before it is looked at. The next verdict, at 38.75 s,
    /// is outside the cooldown and sets the peer aside (purge 2); it is reinstated at 40 s and the cooldown runs to
    /// 70 s, the end of the run (the next verdict would be at 73.75 s).
    #[tokio::test]
    async fn a_relayer_that_stalls_four_seconds_in_five_is_purged_once_per_cooldown_not_once_per_stall()
    -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 50, 5)?;
        let mut flapping = Flapping::new();
        let mut verdicts = Vec::new();
        for _ in 0..280 {
            if world.elapsed == secs(30) {
                // The first purge took the stock through the relayer; the Session makes more.
                world.fill(pseudonym, 50, 0)?;
            }
            let (events, _) = flapping.tick(&mut world).await;
            verdicts.extend(
                events
                    .iter()
                    .filter(|e| matches!(e, AckSilenceEvent::BecameSilent { .. }))
                    .map(|_| world.elapsed),
            );
        }
        let expected_verdicts = (0..14).map(|k| ms(3750 + 5000 * k)).collect::<Vec<_>>();
        assert_eq!(expected_verdicts, verdicts, "a verdict at every stall");
        assert_eq!(vec![ms(3750), ms(38_750)], world.silenced_at, "two purges in 70 s");
        assert_eq!(vec![ReinstateReason::Answered; 2], world.reinstates);
        assert_eq!(2, world.set_asides);
        assert!(world.pings.is_empty(), "each set-aside ended before its first probe");
        assert!(!world.store.is_relayer_silenced(&world.dead_id()));
        Ok(())
    }

    // ---- the common-mode guard ----

    /// Waiting for corroboration: the store is asked again after 1 s, then 2, 4, 8, 16 and 30 s, and a retry that
    /// is not due asks for nothing. No probe, no reinstatement and no eviction booking meanwhile.
    #[test]
    fn a_peer_not_corroborated_is_asked_again_after_one_second_doubling_to_thirty() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false)
        );
        assert!(policy.uncorroborated(&a, t0), "the first answer of an episode");
        assert!(policy.is_waiting(&a));

        let mut at = t0;
        for wait in [1, 2, 4, 8, 16, 30, 30, 30] {
            let due = at + secs(wait);
            assert!(
                policy.step(due - ms(1), &[], |_| true, |_| false).is_empty(),
                "nothing before {wait} s"
            );
            assert_eq!(
                vec![SetAsideAction::SetAside(a)],
                policy.step(due, &[], |_| true, |_| false),
                "asked again {wait} s after the last answer"
            );
            assert!(!policy.uncorroborated(&a, due), "a retry does not start an episode");
            at = due;
        }
    }

    #[test]
    fn a_waiting_peer_is_not_probed_reinstated_or_expired_before_set_aside_max() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        policy.uncorroborated(&a, t0);
        for k in 1..=500 {
            let now = t0 + secs(k);
            let actions = policy.step(now, &[], |_| true, |_| false);
            assert!(
                actions.iter().all(|a| matches!(a, SetAsideAction::SetAside(_))),
                "at {k} s: {actions:?}"
            );
            if !actions.is_empty() {
                policy.uncorroborated(&a, now);
            }
        }
        assert!(policy.is_set_aside(&a) && policy.is_waiting(&a));
    }

    #[test]
    fn an_answer_or_a_lapsed_verdict_ends_the_waiting() {
        let (mut policy, t0, (a, b)) = (policy(), Instant::now(), (peer(), peer()));
        policy.step(t0, &[silent(a), silent(b)], |_| true, |_| false);
        policy.uncorroborated(&a, t0);
        policy.uncorroborated(&b, t0);

        // `a` answers, `b`'s verdict lapses (the node went blind).
        let actions = policy.step(
            t0 + ms(500),
            &[answering(a), lapsed(b, LapseReason::Blind)],
            |_| false,
            |_| false,
        );
        assert!(actions.is_empty(), "nothing to reinstate, nothing to ask: {actions:?}");
        assert!(!policy.is_set_aside(&a) && !policy.is_set_aside(&b));
        assert_eq!(0, policy.set_aside_count());
        // The next verdict starts a new episode, with no cooldown in the way.
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(5), &[silent(a)], |_| true, |_| false)
        );
        assert!(policy.uncorroborated(&a, t0 + secs(5)), "a new episode");
    }

    #[test]
    fn the_cooldown_still_defers_a_peer_that_would_wait() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + ms(2000), &[answering(a)], false, true);
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(12_000), &[silent(a)], true, false)
        );
        assert!(!policy.is_set_aside(&a), "deferred, and not waiting either");
        // The cooldown ends 30 s after the answer: the set-aside is asked for, and may then wait.
        let end = t0 + ms(2000) + COOLDOWN;
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(end, &[], |_| true, |_| false)
        );
        assert!(policy.uncorroborated(&a, end));
    }

    #[test]
    fn a_waiting_peer_is_dropped_after_set_aside_max_and_judged_afresh() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let max = ReturnRelayerSilenceConfig::default().set_aside_max;
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        policy.uncorroborated(&a, t0);
        let mut now = t0;
        while now + secs(30) < t0 + max {
            now += secs(30);
            if !policy.step(now, &[], |_| true, |_| false).is_empty() {
                policy.uncorroborated(&a, now);
            }
        }
        assert!(policy.is_waiting(&a));
        assert_eq!(
            vec![SetAsideAction::Dropped(a)],
            policy.step(t0 + max, &[], |_| true, |_| false)
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty(), "no escalation, no reinstatement");
    }

    // ---- the task: who answers ----

    /// A network of peers on explicit instants, with a judge and a policy, a real store and the application of the
    /// actions as the node's task does it.
    struct Net {
        step: AckSilenceStep,
        start: Instant,
        elapsed: Duration,
        peers: Vec<(OffchainPublicKey, u64, u64)>,
        /// Whether each peer acknowledges what it is sent.
        acking: Vec<bool>,
        /// Whether each peer is sent packets at all.
        sending: Vec<bool>,
        store: MemorySurbStore,
        silenced_ids: SilencedIds,
        pings: usize,
        /// When the store set a peer aside, per peer index.
        silenced_at: Vec<(usize, Duration)>,
        /// `(index, stock_sessions)` of every uncorroborated answer.
        uncorroborated: Vec<(usize, usize)>,
        /// What the Sessions were told was evicted, per pseudonym.
        booked: Vec<(HoprPseudonym, u64)>,
        /// When the store was asked about each relayer (set aside, not corroborated, or refreshed), per peer index.
        attempts: Vec<(usize, Duration)>,
    }

    impl Net {
        /// Peers `0..n`, with key id `i + 1`, all acknowledging.
        fn new(n: usize, cfg: ReturnRelayerSilenceConfig) -> Self {
            Self {
                step: AckSilenceStep::new(cfg),
                start: Instant::now(),
                elapsed: Duration::ZERO,
                peers: (0..n).map(|_| (peer(), 0, 0)).collect(),
                acking: vec![true; n],
                sending: vec![true; n],
                store: MemorySurbStore::default(),
                silenced_ids: SilencedIds::default(),
                pings: 0,
                silenced_at: Vec::new(),
                uncorroborated: Vec::new(),
                booked: Vec::new(),
                attempts: Vec::new(),
            }
        }

        fn key(&self, i: usize) -> OffchainPublicKey {
            self.peers[i].0
        }

        fn id(i: usize) -> HoprKeyIdent {
            HoprKeyIdent::from(i as u32 + 1)
        }

        /// Stores SURBs of `pseudonym` through the given peers, one each, in order, ids from `first`.
        fn stock(&self, pseudonym: HoprPseudonym, through: &[usize], first: u8) -> anyhow::Result<()> {
            self.store.admit(&pseudonym, 1000);
            let batch = through
                .iter()
                .enumerate()
                .map(|(n, i)| Ok(([first + n as u8; 8], surb_via(Self::id(*i), 2)?)))
                .collect::<anyhow::Result<Vec<_>>>()?;
            self.store.insert_surbs(pseudonym, batch);
            Ok(())
        }

        fn held(&self, pseudonym: &HoprPseudonym) -> usize {
            self.store.tier_lens(pseudonym).map_or(0, |(s, p)| s + p)
        }

        /// Ticks of 250 ms up to and including `until`: every peer is sent 10 packets per tick, and acknowledges
        /// them if it is `acking`.
        async fn run(&mut self, until: Duration) {
            while self.elapsed + ms(250) <= until {
                self.elapsed += ms(250);
                for (i, (_, sent, acked)) in self.peers.iter_mut().enumerate() {
                    if self.sending[i] {
                        *sent += 10;
                    }
                    if self.acking[i] && self.sending[i] {
                        *acked += 10;
                    }
                }
                let now = self.start + self.elapsed;
                let (_, actions) = self.step.tick(now, self.peers.clone());
                let answering = self.step.answering_peers();
                let keys: HashMap<_, _> = self.peers.iter().enumerate().map(|(i, (k, ..))| (*k, i)).collect();
                let booked = std::cell::RefCell::new(Vec::new());
                let applied = apply_actions(
                    &actions,
                    now,
                    &self.store,
                    |peer| keys.get(peer).map(|i| Self::id(*i)),
                    &answering,
                    &mut self.silenced_ids,
                    |pseudonym, count| {
                        booked.borrow_mut().push((*pseudonym, count));
                        true
                    },
                    |_| {
                        self.pings += 1;
                        true
                    },
                )
                .await;
                self.booked.extend(booked.into_inner());
                self.step.applied(&applied, now);
                self.attempts.extend(
                    applied
                        .silenced
                        .iter()
                        .chain(&applied.refreshed)
                        .chain(applied.uncorroborated.iter().map(|(p, _)| p))
                        .map(|p| (keys[p], self.elapsed)),
                );
                self.silenced_at
                    .extend(applied.silenced.iter().map(|p| (keys[p], self.elapsed)));
                self.uncorroborated
                    .extend(applied.uncorroborated.iter().map(|(p, n)| (keys[p], *n)));
            }
        }
    }

    #[tokio::test]
    async fn the_answering_peers_leave_out_the_peer_set_aside_waiting_ones_and_those_just_recovered()
    -> anyhow::Result<()> {
        // Peer 0 dies; 1 and 2 are healthy; 3 is silent for a while and answers again; 4 is silent for good.
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2], 1)?;
        net.run(ms(500)).await;
        net.acking[3] = false;
        net.acking[4] = false;
        net.run(secs(3)).await;
        // 3 and 4 were judged silent at about 2.5 s, and are waiting: no SURB of theirs, nothing answers for them.
        assert!(net.step.judge().is_silent(&net.key(3)) && net.step.judge().is_silent(&net.key(4)));
        assert!(net.step.policy().is_some_and(|p| p.is_waiting(&net.key(3))));
        let answering = net.step.answering_peers();
        assert_eq!(
            HashSet::from([net.key(0), net.key(1), net.key(2)]),
            answering,
            "the fresh peers, and not those waiting"
        );

        // Peer 0 dies: it is judged, set aside (1 and 2 vouch for the stock) and is out of the set at once.
        net.acking[0] = false;
        net.run(secs(6)).await;
        assert_eq!(1, net.silenced_at.len());
        assert_eq!(0, net.silenced_at[0].0);
        assert_eq!(
            HashSet::from([net.key(1), net.key(2)]),
            net.step.answering_peers(),
            "the set-aside peer is left out"
        );

        // Peer 3 comes back: it comes out of a silence, and counts again only `2 * silence_after` later.
        net.acking[3] = true;
        net.run(net.elapsed + ms(250)).await;
        let came_back = net.elapsed;
        let silence_after = ReturnRelayerSilenceConfig::default().silence_after;
        assert!(net.step.judge().fresh_peers().any(|p| *p == net.key(3)));
        assert!(!net.step.answering_peers().contains(&net.key(3)));
        net.run(came_back + silence_after * 2 - ms(250)).await;
        assert!(net.step.judge().fresh_peers().any(|p| *p == net.key(3)));
        assert!(!net.step.answering_peers().contains(&net.key(3)));
        net.run(came_back + silence_after * 2).await;
        assert!(net.step.answering_peers().contains(&net.key(3)));
        Ok(())
    }

    // ---- the outage: all first relayers silent, a peer that is no first relayer keeps answering ----

    /// Four relayers (peers 0 to 3, key ids 1 to 4) share one ring; peer 4 (key id 5) holds no SURB of it and keeps
    /// acknowledging. All four stop answering at once (the common outage), but traffic to them resumes 0, 1, 2 and
    /// 3 s later, so that they are judged one after the other, 1 s apart. Returns the net at 12 s, after all four
    /// were judged.
    async fn outage() -> anyhow::Result<(Net, HoprPseudonym)> {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
            net.sending[i] = false;
        }
        for i in 0..4 {
            net.sending[i] = true;
            net.run(ms(500) + secs(i as u64 + 1)).await;
        }
        net.run(secs(12)).await;
        Ok((net, pseudonym))
    }

    /// The relayers go silent one after the other (1 s apart) instead: the first is judged while the others still
    /// answer, and that is a corroborated death, as the rule says. The ones judged later find nobody left.
    #[tokio::test]
    async fn relayers_that_go_silent_one_after_the_other_lose_only_the_first() -> anyhow::Result<()> {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
            net.run(ms(500) + secs(i as u64 + 1)).await;
        }
        net.run(secs(12)).await;
        // Peers 1 and 2 may be corroborated too, by a relayer that is still answering at their verdict; the last
        // relayer to go silent never is, and it is the one whose SURBs must be left.
        assert_eq!(Some(0), net.silenced_at.first().map(|(i, _)| *i));
        assert!(net.silenced_at.iter().all(|(i, _)| *i != 3), "{:?}", net.silenced_at);
        assert!(net.step.policy().is_some_and(|p| p.is_waiting(&net.key(3))));
        assert!(!net.store.is_relayer_silenced(&Net::id(3)));
        assert!(net.held(&pseudonym) >= 3, "the stock of the last relayer is kept");
        Ok(())
    }

    #[tokio::test]
    async fn an_outage_of_every_first_relayer_marks_nothing_and_purges_nothing() -> anyhow::Result<()> {
        let (net, pseudonym) = outage().await?;
        for i in 0..4 {
            assert!(net.step.judge().is_silent(&net.key(i)), "peer {i} is judged silent");
            assert!(net.step.policy().is_some_and(|p| p.is_waiting(&net.key(i))));
            assert!(!net.store.is_relayer_silenced(&Net::id(i)), "peer {i} is not refused");
        }
        assert!(net.silenced_at.is_empty());
        assert_eq!(0, net.store.silenced_relayer_count());
        assert_eq!(12, net.held(&pseudonym), "the ring keeps every SURB");
        assert_eq!(0, net.pings, "no probe while waiting");
        assert_eq!(
            HashSet::from([0, 1, 2, 3]),
            net.uncorroborated.iter().map(|(i, _)| *i).collect::<HashSet<_>>()
        );
        assert!(net.uncorroborated.iter().all(|(_, rings)| *rings == 1));
        // The stock is whole and usable: nothing is refused at pop.
        let mut popped = 0;
        while net.store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some() {
            popped += 1;
        }
        assert_eq!(12, popped);
        assert_eq!(0, net.store.take_discarded_surbs(&pseudonym).total());
        Ok(())
    }

    #[tokio::test]
    async fn after_the_outage_all_four_answering_again_purges_nothing_and_ends_the_waiting() -> anyhow::Result<()> {
        let (mut net, pseudonym) = outage().await?;
        // They come back within one second of each other.
        for i in 0..4 {
            net.acking[i] = true;
            net.run(net.elapsed + ms(250)).await;
        }
        net.run(secs(30)).await;
        assert!(net.silenced_at.is_empty(), "{:?}", net.silenced_at);
        assert_eq!(0, net.store.silenced_relayer_count());
        assert_eq!(12, net.held(&pseudonym));
        assert_eq!(
            0,
            net.step.policy().map_or(1, |p| p.set_aside_count()),
            "waiting states gone"
        );
        assert_eq!(0, net.pings);
        Ok(())
    }

    #[tokio::test]
    async fn after_the_outage_one_relayer_back_gets_the_others_purged_only_after_two_silence_afters()
    -> anyhow::Result<()> {
        let (mut net, pseudonym) = outage().await?;
        net.acking[0] = true;
        net.run(net.elapsed + ms(250)).await;
        let back = net.elapsed;
        let wait = ReturnRelayerSilenceConfig::default().silence_after * 2;
        net.run(back + secs(60)).await;

        assert!(!net.silenced_at.is_empty(), "set aside once the relayer vouches");
        assert!(
            net.silenced_at.iter().all(|(i, at)| *i != 0 && *at >= back + wait),
            "not before 2 * silence_after: back at {back:?}, {:?}",
            net.silenced_at
        );
        assert_eq!(
            HashSet::from([1, 2, 3]),
            net.silenced_at.iter().map(|(i, _)| *i).collect::<HashSet<_>>()
        );
        assert!(!net.store.is_relayer_silenced(&Net::id(0)));
        assert_eq!(
            3,
            net.held(&pseudonym),
            "the SURBs of the three are purged, those of the relayer kept"
        );
        // Nothing was refused before the purge: the stock was whole until then.
        Ok(())
    }

    #[tokio::test]
    async fn one_of_four_dead_while_three_answer_is_set_aside_and_purged_at_the_first_attempt() -> anyhow::Result<()> {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(10)).await;
        assert_eq!(1, net.silenced_at.len(), "{:?}", net.silenced_at);
        assert_eq!(0, net.silenced_at[0].0);
        assert!(net.uncorroborated.is_empty(), "never waited");
        assert!(net.store.is_relayer_silenced(&Net::id(0)));
        assert_eq!(6, net.held(&pseudonym));
        Ok(())
    }

    // ---- fix round 1: witnesses, retries, refreshes ----

    /// The reviewer's run: five peers, SURBs through peers 0 to 3 (two each). 0 to 3 stop answering at 0.5 s (and keep
    /// being sent to), peer 4, which holds none of the stock, at 3 s. Nobody is heard for a while, so the verdicts
    /// lapse (the node is blind). Peers 0 and 4 answer again at 15 s, 1 to 3 at 18 s. Peers 0 and 4 have just come out
    /// of a silence and vouch for nobody at 17.25 s, so nothing is purged then, nor later.
    #[tokio::test]
    async fn the_first_peers_to_answer_after_a_blind_outage_get_nobody_purged() -> anyhow::Result<()> {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
        }
        net.run(secs(3)).await;
        net.acking[4] = false;
        net.run(secs(15)).await;
        assert!(
            net.silenced_at.is_empty(),
            "nobody could vouch before: {:?}",
            net.silenced_at
        );
        net.acking[0] = true;
        net.acking[4] = true;
        net.run(ms(17_250)).await;
        assert!(net.silenced_at.is_empty(), "{:?}", net.silenced_at);
        assert_eq!(8, net.held(&pseudonym));
        for i in 1..4 {
            net.acking[i] = true;
        }
        net.run(secs(40)).await;
        assert!(net.silenced_at.is_empty(), "{:?}", net.silenced_at);
        assert_eq!(0, net.store.silenced_relayer_count());
        assert_eq!(8, net.held(&pseudonym), "the stock at the end");
        Ok(())
    }

    /// A relayer that is sent too few packets for a verdict (fewer than `min_unacked` in its gap) and answers again
    /// after a silence comes out of it all the same: it vouches for nobody for `2 * silence_after`, then does.
    #[tokio::test]
    async fn a_peer_that_never_had_a_verdict_and_comes_back_is_no_witness_for_two_silence_afters() -> anyhow::Result<()>
    {
        let mut net = Net::new(3, ReturnRelayerSilenceConfig::default());
        net.run(ms(500)).await;
        // Peer 0 gets one packet that nobody acknowledges for 3 s, and nothing else.
        net.acking[0] = false;
        net.run(ms(750)).await;
        net.sending[0] = false;
        net.run(secs(4)).await;
        assert!(
            !net.step.judge().is_silent(&net.key(0)),
            "too little traffic for a verdict"
        );
        assert!(!net.step.judge().witnesses().any(|p| *p == net.key(0)));
        net.sending[0] = true;
        net.acking[0] = true;
        net.run(net.elapsed + ms(250)).await;
        let back = net.elapsed;
        let quiet = ReturnRelayerSilenceConfig::default().silence_after * 2;
        assert!(net.step.judge().fresh_peers().any(|p| *p == net.key(0)));
        assert!(!net.step.judge().witnesses().any(|p| *p == net.key(0)));
        net.run(back + quiet - ms(250)).await;
        assert!(!net.step.judge().witnesses().any(|p| *p == net.key(0)));
        net.run(back + quiet).await;
        assert!(net.step.judge().witnesses().any(|p| *p == net.key(0)));
        Ok(())
    }

    /// A peer that was merely idle has no silence to come out of: it is a witness as soon as it is fresh.
    #[tokio::test]
    async fn an_idle_peer_is_a_witness_as_soon_as_it_is_fresh() -> anyhow::Result<()> {
        let mut net = Net::new(3, ReturnRelayerSilenceConfig::default());
        net.run(ms(500)).await;
        net.sending[0] = false;
        net.acking[0] = false;
        net.run(secs(10)).await;
        assert!(
            !net.step.judge().witnesses().any(|p| *p == net.key(0)),
            "not fresh, nothing sent or acknowledged"
        );
        net.sending[0] = true;
        net.acking[0] = true;
        net.run(net.elapsed + ms(250)).await;
        assert!(net.step.judge().witnesses().any(|p| *p == net.key(0)));
        Ok(())
    }

    /// Waiting: a peer becomes a witness that was not one at the last attempt: the store is asked at once (not at the
    /// next scheduled retry), and no relayer is asked twice within a second on that account.
    #[tokio::test]
    async fn a_new_witness_brings_the_next_attempt_forward_at_most_once_a_second() -> anyhow::Result<()> {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let pseudonym = HoprPseudonym::random();
        // Peers 0 and 1 hold the stock; 2, 3 and 4 hold none and answer.
        net.stock(pseudonym, &[0, 1, 0, 1], 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.acking[1] = false;
        // Peer 2 goes silent too, and answers again at 20 s: from then on it, and later peer 3, are new witnesses.
        net.acking[2] = false;
        net.acking[3] = false;
        net.run(secs(20)).await;
        assert!(net.silenced_at.is_empty());
        // Peers 1 (stock) comes back first, so peer 0 has a witness, in 4 s.
        net.acking[1] = true;
        net.acking[2] = true;
        net.run(net.elapsed + ms(250)).await;
        let back = net.elapsed;
        net.acking[3] = true;
        net.run(back + secs(10)).await;
        let first = net.silenced_at.iter().find(|(i, _)| *i == 0).map(|(_, at)| *at);
        assert_eq!(
            Some(back + secs(4)),
            first,
            "set aside the very tick the witness appears"
        );
        let times: Vec<_> = net
            .attempts
            .iter()
            .filter(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .collect();
        assert!(
            times.windows(2).all(|w| w[1] - w[0] >= ms(1000)),
            "at most one attempt a second: {times:?}"
        );
        Ok(())
    }

    /// Confirmed: the pass is repeated, and what became corroborated since is marked and purged and booked like the
    /// first pass; here a ring B that held only the dead relayer's SURBs gets a witness's SURB.
    #[tokio::test]
    async fn the_repeated_pass_marks_a_ring_that_became_corroborated_and_books_what_it_purged() -> anyhow::Result<()> {
        let mut net = Net::new(3, ReturnRelayerSilenceConfig::default());
        let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
        net.stock(a, &[0, 1, 0, 1], 1)?;
        net.stock(b, &[0, 0, 0], 10)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(10)).await;
        assert_eq!(vec![0], net.silenced_at.iter().map(|(i, _)| *i).collect::<Vec<_>>());
        assert_eq!(2, net.held(&a));
        assert_eq!(
            3,
            net.held(&b),
            "B is not corroborated: it keeps and uses the relayer's SURBs"
        );
        let booked_before = net.booked.len();

        // B's Session mints a SURB through the healthy relayer; the next pass purges B's SURBs of the dead one.
        let filled_at = net.elapsed;
        net.stock(b, &[1], 20)?;
        net.run(filled_at + secs(11)).await;
        assert_eq!(1, net.held(&b));
        assert!(
            net.booked[booked_before..].contains(&(b, 3)),
            "booked: {:?}",
            &net.booked[booked_before..]
        );
        assert_eq!(
            1,
            net.silenced_at.len(),
            "still one set-aside; the rest were passes of it"
        );
        Ok(())
    }

    #[test]
    fn a_confirmed_peer_is_due_for_a_pass_every_ten_seconds_and_at_once_when_asked() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        assert!(
            policy.refresh_due(t0 + secs(100)).is_empty(),
            "not confirmed yet: nothing to refresh"
        );
        policy.silenced(&a, t0);
        assert!(policy.refresh_due(t0 + ms(9999)).is_empty());
        assert_eq!(vec![a], policy.refresh_due(t0 + secs(10)));
        policy.refreshed(&a, t0 + secs(12));
        assert!(policy.refresh_due(t0 + secs(21)).is_empty());
        assert_eq!(vec![a], policy.refresh_due(t0 + secs(22)));
        // Asked for at once.
        policy.refreshed(&a, t0 + secs(30));
        policy.retry_now(&a, t0 + secs(31));
        assert_eq!(vec![a], policy.refresh_due(t0 + secs(31)));
    }

    #[test]
    fn a_waiting_peer_asked_to_retry_is_asked_at_the_next_step() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false);
        policy.uncorroborated(&a, t0);
        assert!(policy.step(t0 + ms(250), &[], |_| true, |_| false).is_empty());
        policy.retry_now(&a, t0 + ms(250));
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + ms(250), &[], |_| true, |_| false)
        );
    }

    /// No stock at all is no waiting episode worth an info line and a count; stock that is not corroborated is, once,
    /// also when the waiting lapses and starts again within `set_aside_max`.
    #[test]
    fn only_stock_that_is_not_corroborated_is_counted_once_per_episode_across_a_lapse() {
        let cfg = ReturnRelayerSilenceConfig::default();
        let (mut step, t0, a) = (AckSilenceStep::new(cfg), Instant::now(), peer());
        let wait = |step: &mut AckSilenceStep, at: Instant, stock: usize| {
            let policy = step.policy.as_mut().expect("policy");
            policy.step(at, &[silent(a)], |_| true, |_| false);
            step.applied(
                &Applied {
                    uncorroborated: vec![(a, stock)],
                    ..Default::default()
                },
                at,
            )
        };
        assert_eq!(0, wait(&mut step, t0, 0), "no SURB held through it: not counted");
        assert_eq!(1, wait(&mut step, t0 + secs(1), 3), "stock appears: counted");
        assert_eq!(0, wait(&mut step, t0 + secs(2), 3), "same episode");
        // The verdict lapses, and comes again.
        let policy = step.policy.as_mut().expect("policy");
        policy.step(t0 + secs(3), &[lapsed(a, LapseReason::Blind)], |_| false, |_| false);
        assert!(!policy.is_set_aside(&a));
        assert_eq!(
            0,
            wait(&mut step, t0 + secs(5), 3),
            "within set_aside_max of the first: counted once"
        );
        let later = t0 + cfg.set_aside_max + secs(2);
        assert_eq!(1, wait(&mut step, later, 3), "a new episode much later counts again");
    }

    // ---- the extra attempt on a new witness, narrowed ----

    /// The step driven by hand: peers are introduced one by one (so that each can become a witness for the first
    /// time), and each tick sends 10 packets to, and has 10 acknowledged by, the peers asked to answer.
    struct Manual {
        step: AckSilenceStep,
        start: Instant,
        elapsed: Duration,
        peers: Vec<(OffchainPublicKey, u64, u64)>,
    }

    impl Manual {
        /// A step with `a`, the relayer, already set aside and waiting, its timer pushed out to 30 s; `stock` is what
        /// the store said about it.
        fn waiting(stock: usize) -> (Self, OffchainPublicKey) {
            let a = peer();
            let mut step = AckSilenceStep::new(ReturnRelayerSilenceConfig::default());
            let t0 = Instant::now();
            let policy = step.policy.as_mut().expect("policy");
            policy.step(t0, &[silent(a)], |_| true, |_| false);
            // Six answers of the store leave the next retry 30 s away: the timer stays out of the way.
            for _ in 0..5 {
                policy.uncorroborated(&a, t0);
            }
            let mut manual = Self {
                step,
                start: t0,
                elapsed: Duration::ZERO,
                peers: Vec::new(),
            };
            manual.attempt(a, stock);
            (manual, a)
        }

        fn attempt(&mut self, a: OffchainPublicKey, stock: usize) {
            let now = self.start + self.elapsed;
            self.step.applied(
                &Applied {
                    uncorroborated: vec![(a, stock)],
                    ..Default::default()
                },
                now,
            );
        }

        fn introduce(&mut self) -> OffchainPublicKey {
            let p = peer();
            self.peers.push((p, 10, 10));
            p
        }

        /// One tick of 250 ms in which the peers in `answering` answer; returns what the step asks.
        fn tick(&mut self, answering: &[OffchainPublicKey]) -> Vec<SetAsideAction> {
            self.elapsed += ms(250);
            for (key, sent, acked) in self.peers.iter_mut().filter(|(key, ..)| answering.contains(key)) {
                let _ = key;
                *sent += 10;
                *acked += 10;
            }
            self.step.tick(self.start + self.elapsed, self.peers.clone()).1
        }

        fn run(&mut self, secs_: u64, answering: &[OffchainPublicKey]) -> Vec<SetAsideAction> {
            (0..secs_ * 4).flat_map(|_| self.tick(answering)).collect()
        }
    }

    #[test]
    fn a_witness_that_goes_and_comes_back_does_not_bring_a_second_extra_attempt() {
        let (mut m, a) = Manual::waiting(3);
        let c = m.introduce();
        m.run(2, &[c]);
        let b = m.introduce();
        // `b` is introduced at the next tick and is fresh from the one after: a witness for the first time.
        let first = m.run(2, &[c, b]);
        assert!(first.contains(&SetAsideAction::SetAside(a)), "{first:?}");
        m.attempt(a, 3);

        // It goes quiet (idle, so not out of any silence), then answers again: a witness again, but not a new one.
        m.run(3, &[c]);
        let again = m.run(3, &[c, b]);
        assert!(!again.contains(&SetAsideAction::SetAside(a)), "{again:?}");

        // Another peer that becomes a witness for the first time does.
        let d = m.introduce();
        let third = m.run(2, &[c, b, d]);
        assert!(third.contains(&SetAsideAction::SetAside(a)), "{third:?}");
    }

    #[test]
    fn a_relayer_without_stock_is_retried_by_the_timer_only() {
        let (mut m, a) = Manual::waiting(0);
        let c = m.introduce();
        m.run(2, &[c]);
        let b = m.introduce();
        let early = m.run(5, &[c, b]);
        assert!(
            !early.contains(&SetAsideAction::SetAside(a)),
            "no extra attempt for a relayer with no SURB at all: {early:?}"
        );
        // The timer (30 s after the last answer of the store) still asks.
        let later = m.run(30, &[c, b]);
        assert!(later.contains(&SetAsideAction::SetAside(a)));
    }

    /// An episode that ended because the relayer answered is over: the next one is counted again, however soon.
    #[test]
    fn an_answer_ends_the_episode_for_the_count() {
        let cfg = ReturnRelayerSilenceConfig::default();
        let (mut step, t0, a) = (AckSilenceStep::new(cfg), Instant::now(), peer());
        let wait = |step: &mut AckSilenceStep, at: Instant| {
            step.policy
                .as_mut()
                .expect("policy")
                .step(at, &[silent(a)], |_| true, |_| false);
            step.applied(
                &Applied {
                    uncorroborated: vec![(a, 3)],
                    ..Default::default()
                },
                at,
            )
        };
        assert_eq!(1, wait(&mut step, t0));
        // It answers at 30 s (first sight, then a rising acknowledged total).
        step.tick(t0 + secs(30), [(a, 10, 10)]);
        step.tick(t0 + secs(30) + ms(250), [(a, 20, 20)]);
        assert!(step.judge().answered_now(&a));
        assert!(!step.policy().expect("policy").is_set_aside(&a), "the waiting ended");
        assert_eq!(1, wait(&mut step, t0 + secs(200)), "a new episode is counted again");
    }

    /// The per-ring rule at the node: Session A holds SURBs through R0 and a healthy relayer, Session B through R0 to
    /// R3, and R0 to R3 all go silent. A's SURBs of R0 are purged and A refuses R0; B is not corroborated, so it keeps
    /// every SURB and its pops still hand out R0's.
    #[tokio::test]
    async fn a_ring_nobody_vouches_for_keeps_using_the_silent_relayers_while_another_refuses_one() -> anyhow::Result<()>
    {
        let mut net = Net::new(5, ReturnRelayerSilenceConfig::default());
        let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
        net.stock(a, &[0, 4, 0, 4], 1)?;
        net.stock(b, &[0, 1, 2, 3, 0, 1, 2, 3], 10)?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
        }
        net.run(secs(12)).await;

        assert!(net.store.is_relayer_silenced(&Net::id(0)), "R0 is set aside, in A");
        assert_eq!(
            Some((0, 2)),
            net.store.tier_lens(&a),
            "A lost its SURBs of R0 and keeps the healthy ones"
        );
        assert_eq!(8, net.held(&b), "B keeps every SURB");
        assert!((1..4).all(|i| !net.store.is_relayer_silenced(&Net::id(i))));

        // A refuses R0 from now on, B does not.
        net.stock(a, &[0], 30)?;
        let popped = |pseudonym| {
            std::iter::from_fn(|| net.store.find_surb(SurbMatcher::Pseudonym(pseudonym)))
                .map(|found| found.surb.first_relayer)
                .collect::<Vec<_>>()
        };
        assert_eq!(vec![Net::id(4); 2], popped(a), "A hands out no SURB through R0");
        assert_eq!(1, net.store.take_discarded_surbs(&a).total());
        let from_b = popped(b);
        assert_eq!(8, from_b.len(), "B's pops hand out every SURB");
        assert_eq!(2, from_b.iter().filter(|id| **id == Net::id(0)).count());
        assert_eq!(0, net.store.take_discarded_surbs(&b).total());
        Ok(())
    }
}
