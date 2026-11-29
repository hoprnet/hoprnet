//! Acting on the verdicts of the [ack silence judge](super::ack_silence) at the replying node.
//!
//! A relayer judged silent is *set aside* as the first hop of return paths: the SURB store drops the SURBs
//! it holds through it and stops spending them (see [`SurbStore::silence_relayer`]), and the Sessions
//! those SURBs belonged to are told they are gone.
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
//! The purge runs on the blocking pool behind a `catch_unwind`. The guard only has an effect where panics unwind:
//! the workspace sets `panic = "abort"` for the `dev`, `candidate` and `release` profiles, so in a node a panic in the
//! purge aborts the process, and since all state is in memory nothing stale survives the restart. The guard is kept,
//! at no cost, for the profiles that do unwind (the test profile).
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
use hopr_protocol_hopr::SurbStore;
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
}

impl SetAside {
    fn new(now: Instant, probe_backoff_initial: Duration, lifetime: Duration) -> Self {
        Self {
            since: now,
            confirmed_at: None,
            lifetime,
            next_probe: now,
            backoff: probe_backoff_initial,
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
        }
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
                // The verdict is gone, and so is what a deferral waited for. A set-aside peer stays so.
                AckSilenceEvent::VerdictLapsed { peer, .. } => {
                    self.deferred.remove(peer);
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

        // The store is told again about the peers it was not told about yet.
        for (peer, state) in &self.set_aside {
            if state.confirmed_at.is_none() && !actions.contains(&SetAsideAction::SetAside(*peer)) {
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
}

impl AckSilenceStep {
    pub fn new(cfg: ReturnRelayerSilenceConfig) -> Self {
        Self {
            judge: AckSilenceJudge::new(cfg),
            policy: cfg.set_aside.then(|| SetAsidePolicy::new(&cfg)),
        }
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
        let actions = match self.policy.as_mut() {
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
    /// (a ping counts as sent once it is queued in the ping channel, whether or not it was ever answered), and
    /// the peers the store now refuses.
    pub fn applied(&mut self, applied: &Applied, now: Instant) {
        if let Some(policy) = self.policy.as_mut() {
            applied.silenced.iter().for_each(|peer| policy.silenced(peer, now));
            applied.probed.iter().for_each(|peer| policy.probe_sent(peer, now));
        }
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
    /// The peers the store was told to refuse.
    pub silenced: Vec<OffchainPublicKey>,
}

/// How the purge of a set-aside went on the blocking pool.
enum Offloaded {
    Done(Vec<(HoprPseudonym, hopr_protocol_hopr::DiscardedSurbs)>),
    /// The pool refused the task before it ran.
    Refused(String),
    /// The task panicked.
    Panicked,
}

/// Runs the purge of `relayer` on the blocking pool. The store refuses the relayer already; this is the walk over
/// its rings.
///
/// `spawn_blocking` hands a panic of the task on to whoever awaits it, so the await is guarded with `catch_unwind`.
/// That guard only has an effect where panics unwind: the workspace sets `panic = "abort"` for the `dev`,
/// `candidate` and `release` profiles, and in a node built with any of them a panic in the purge aborts the process
/// (all of the store's state is in memory, so nothing stale outlives it). The guard costs nothing and is kept for the
/// profiles that unwind, the test profile among them, where it keeps the detector task alive and the relayer
/// silenced. A purge that is cancelled (the task is dropped on shutdown) is simply lost, and so is its booking,
/// which is acceptable at shutdown.
async fn offload_purge<S: SurbStore + Send + 'static>(store: S, relayer: HoprKeyIdent) -> Offloaded {
    use futures::FutureExt;

    let purge =
        hopr_utils::parallelize::cpu::spawn_blocking(move || store.purge_silenced_relayer(&relayer), "surb_silence");
    match std::panic::AssertUnwindSafe(purge).catch_unwind().await {
        Ok(Ok(purged)) => Offloaded::Done(purged),
        Ok(Err(error)) => Offloaded::Refused(error.to_string()),
        Err(_) => Offloaded::Panicked,
    }
}

/// The purge of a set-aside: offloaded, and inline if the pool refuses it. `None` if it panicked and the panic was
/// caught (see [`offload_purge`]: only where panics unwind), in which case nothing is booked; the relayer stays
/// silenced (it was marked before) and the SURBs the purge did not get to are refused at pop time and booked through
/// the tally.
async fn purge<S, Fut>(
    store: &S,
    relayer: HoprKeyIdent,
    peer: &OffchainPublicKey,
    offload: impl FnOnce(S) -> Fut,
) -> Option<Vec<(HoprPseudonym, hopr_protocol_hopr::DiscardedSurbs)>>
where
    S: SurbStore + Clone,
    Fut: std::future::Future<Output = Offloaded>,
{
    match offload(store.clone()).await {
        Offloaded::Done(purged) => Some(purged),
        // A full pool refuses the task before it runs; waiting for a tick would leave the set-aside half done.
        Offloaded::Refused(error) => {
            tracing::debug!(target: LOG_TARGET, %peer, %error, "blocking pool full, purging inline");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.purge_silenced_relayer(&relayer)))
                .inspect_err(|_| tracing::error!(target: LOG_TARGET, %peer, "the purge of a set-aside panicked"))
                .ok()
        }
        Offloaded::Panicked => {
            tracing::error!(target: LOG_TARGET, %peer, "the purge of a set-aside panicked, the relayer stays silenced");
            None
        }
    }
}

/// Applies the actions to the SURB store and the Sessions, and returns what was done.
///
/// `key_to_id` maps a peer to the identifier its SURBs carry as their first relayer. A peer it does not know yet is
/// left for the next step, which the policy asks again for ([`SetAsidePolicy`] re-emits `SetAside` until told it was
/// silenced), so that a mapping that appears late still gets the peer silenced. `silenced_ids` holds the identifier of
/// each peer silenced in the store, and is what a reinstatement un-silences by: looking the key up again could fail
/// after it had succeeded, and leave the store silenced for good. `ping` sends a probe ping to a peer and says whether
/// it went out. `book_evicted` books `count` SURBs, which the store dropped, as evicted in the Session of the
/// pseudonym, and says whether there was one (a pseudonym with no Session is skipped).
///
/// The purge walks every ring of the store, so it runs on the blocking pool and not on the task's runtime worker. The
/// store refuses the relayer's SURBs before it is queued, from this task, so the pool's queue is no delay to that.
pub async fn apply_actions<S: SurbStore + Clone + Send + 'static>(
    actions: &[SetAsideAction],
    now: Instant,
    store: &S,
    key_to_id: impl Fn(&OffchainPublicKey) -> Option<HoprKeyIdent>,
    silenced_ids: &mut SilencedIds,
    book_evicted: impl Fn(&HoprPseudonym, u64) -> bool,
    mut ping: impl FnMut(&OffchainPublicKey) -> bool,
) -> Applied {
    apply_actions_with(
        actions,
        now,
        store,
        key_to_id,
        silenced_ids,
        book_evicted,
        &mut ping,
        |store, relayer| offload_purge(store, relayer),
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
    silenced_ids: &mut SilencedIds,
    book_evicted: impl Fn(&HoprPseudonym, u64) -> bool,
    ping: &mut impl FnMut(&OffchainPublicKey) -> bool,
    offload: impl Fn(S, HoprKeyIdent) -> Fut,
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
                silenced_ids.ids.insert(*peer, relayer);
                // Refused from this moment on, whatever the pool's queue holds.
                store.mark_relayer_silenced(&relayer);
                applied.silenced.push(*peer);

                let purged = purge(store, relayer, peer, |store| offload(store, relayer))
                    .await
                    .unwrap_or_default();
                let (mut sessions, mut shares, mut plain) = (0, 0, 0);
                for (pseudonym, discarded) in purged {
                    shares += discarded.shares;
                    plain += discarded.plain;
                    if book_evicted(&pseudonym, discarded.total() as u64) {
                        sessions += 1;
                    }
                }
                tracing::info!(target: LOG_TARGET, %peer, sessions, shares, plain, "return relayer set aside");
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
            Self {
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
            }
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
            let batch = (0..via_dead + via_alive)
                .map(|n| Ok(([n as u8 + 1; 8], surb_via(if n < via_dead { dead } else { alive }, 2)?)))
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
            let pinger = &mut self.pinger;
            let applied = apply_actions(
                &actions,
                now,
                &self.store,
                |peer| ids.get(peer).copied(),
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
                let (_, actions) = self.tick(WHILE_DEAD).await;
                if actions.iter().any(|a| matches!(a, SetAsideAction::SetAside(_))) {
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
        world
            .store
            .insert_surbs(unknown, vec![([9u8; 8], surb_via(world.dead_id(), 2)?)]);

        world.run_until_set_aside().await?;
        assert!(world.store.is_relayer_silenced(&world.dead_id()));
        assert_eq!(3, world.held(&a));
        assert_eq!(0, world.held(&b));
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

        // Traffic to the others resumes. The relayer's SURBs are still refused, and nothing is purged again.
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
            booked,
            world.estimators[&pseudonym].evicted.load(Ordering::Relaxed),
            "no second purge is booked"
        );
        // The two older SURBs through the other relayer come first; then the one through the set-aside relayer is
        // refused and booked through the tally, and the last live one is handed out.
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
        assert_eq!(1, world.store.take_discarded_surbs(&pseudonym).total());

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

        // Still dead, and it gets traffic again: a fresh silence sets it aside once more.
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

    /// A store whose purge panics.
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

        fn mark_relayer_silenced(&self, relayer: &HoprKeyIdent) {
            self.0.mark_relayer_silenced(relayer)
        }

        fn purge_silenced_relayer(
            &self,
            _relayer: &HoprKeyIdent,
        ) -> Vec<(HoprPseudonym, hopr_protocol_hopr::DiscardedSurbs)> {
            panic!("the purge fails")
        }

        fn unsilence_relayer(&self, relayer: &HoprKeyIdent) {
            self.0.unsilence_relayer(relayer)
        }
    }

    /// Where panics unwind (the test profile; `dev`, `candidate` and `release` abort instead, so this is no claim about
    /// a node), a panic in the purge does not reach the caller: the relayer stays silenced (it was marked before the
    /// purge was queued), nothing is booked. It is compiled only where panics unwind, because the nightly test job
    /// builds the tests with `-Z panic-abort-tests`.
    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn a_purge_that_unwinds_is_caught_and_leaves_the_relayer_silenced() {
        let (a, relayer) = (peer(), HoprKeyIdent::from(7u32));
        let store = PanickingPurge(MemorySurbStore::default());
        let mut ids = SilencedIds::default();
        let applied = apply_actions(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |_| Some(relayer),
            &mut ids,
            |_, _| panic!("nothing to book"),
            |_| false,
        )
        .await;
        assert_eq!(vec![a], applied.silenced, "the peer counts as silenced");
        assert!(store.0.is_relayer_silenced(&relayer));
        assert_eq!(Some(&relayer), ids.get(&a));

        // And the task carries on: the reinstatement un-silences.
        apply_actions(
            &[SetAsideAction::Reinstate {
                peer: a,
                reason: ReinstateReason::Answered,
                set_aside_for: Duration::ZERO,
            }],
            Instant::now(),
            &store,
            |_| None,
            &mut ids,
            |_, _| false,
            |_| false,
        )
        .await;
        assert!(!store.0.is_relayer_silenced(&relayer));
    }

    /// The store refuses the relayer before the purge is handed to the pool: whatever the pool's queue holds, the
    /// relayer is already out of use when the offload starts.
    #[tokio::test]
    async fn the_relayer_is_refused_before_the_purge_is_queued() -> anyhow::Result<()> {
        let (a, relayer, pseudonym) = (peer(), HoprKeyIdent::from(7u32), HoprPseudonym::random());
        let store = MemorySurbStore::default();
        store.admit(&pseudonym, 100);
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, 2)?)]);
        let refused_when_queued = std::sync::atomic::AtomicBool::new(false);
        let mut ids = SilencedIds::default();
        apply_actions_with(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |_| Some(relayer),
            &mut ids,
            |_, _| true,
            &mut |_| false,
            |store: MemorySurbStore, relayer| {
                refused_when_queued.store(store.is_relayer_silenced(&relayer), Ordering::Relaxed);
                async move { Offloaded::Done(store.purge_silenced_relayer(&relayer)) }
            },
        )
        .await;
        assert!(refused_when_queued.load(Ordering::Relaxed));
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
        let applied = apply_actions_with(
            &[SetAsideAction::SetAside(a)],
            Instant::now(),
            &store,
            |_| Some(relayer),
            &mut ids,
            |pseudonym, count| {
                booked.lock().expect("lock").push((*pseudonym, count));
                true
            },
            &mut |_| false,
            |_, _| async { Offloaded::Refused("queue full".into()) },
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
}
