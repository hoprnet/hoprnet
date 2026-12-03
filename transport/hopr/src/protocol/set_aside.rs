//! Acting on the verdicts of the ack silence judge at the replying node.
//!
//! A relayer judged silent is *set aside* as the first hop of return paths: the Exit keeps the SURBs it holds through
//! it for last (`SurbStore::hold_relayer_aside`); when the SURBs are purged (`SurbStore::set_aside_relayer`) the
//! Sessions they belonged to are told they are gone.
//!
//! This is off by default (`ReturnRelayerSilenceConfig::set_aside`): the judge then runs in shadow mode, nothing here
//! acts, and the node does not tell its Entry that it sets relayers aside.
//!
//! # The hold
//!
//! At the verdict the Exit keeps the relayer's SURBs and spends them last, only when a ring has nothing else: the first
//! pass, and the repeats before `hold` (10 s by default; 0 switches the hold off and the first pass purges) has passed
//! since the confirmation, are *hold* passes. Held SURBs stay in the level the Session reports and are booked nowhere
//! (a level report only ever loses SURBs, so what is kept must not be booked). A relayer that is a witness again within
//! the hold (see below) is taken back (`SurbStore::unsilence_relayer`) and its SURBs return to the places their arrival
//! gives them: nothing was lost.
//!
//! When the hold runs out with the relayer still set aside, `SetAsideAction::GiveUp` runs a *refuse* pass: the held
//! SURBs and what arrived since are dropped and booked once as evicted (cause `silenced`), and later passes refuse. A
//! ring that appears or becomes corroborated later is purged directly; one held because nobody vouched for it at the
//! give-up is given up when somebody does. An expiry of `set_aside_max` returns what is still held to service.
//!
//! The log has one line per event: `return relayer held aside`, `return relayer taken back` (with `held_for_ms`),
//! `return relayer given up` and, with the hold off or for a relayer purged at once, `return relayer set aside`.
//!
//! # The common-mode guard
//!
//! Purging only helps when healthy SURBs remain to be spent instead; when every first relayer of a stock is silent, it
//! costs the stock the Exit needs when the path returns. So a relayer is set aside in a ring only when another first
//! return relayer of the same stock, a *witness*, is answering. The store checks this per ring, in the pass that also
//! does the purge, against the key ids of `AckSilenceStep::answering_peers`: the judge's witnesses
//! (`AckSilenceJudge::witnesses`: fresh, and not just out of a silence of their own) less the peers set aside or
//! waiting. The mark is a property of the ring, not of the node (a ring that is not corroborated keeps using the
//! relayer's SURBs while others refuse them), and is set at the end of the pass, so a relayer that is not corroborated
//! is never refused, not even for a moment; the refusal starts after the pool's queue delay plus one pass.
//!
//! A relayer the store sets aside in no ring for want of a witness is *waiting*: nothing is refused, probed or booked
//! and no reinstatement follows. The store is asked again after 1 s, then 2 s, 4 s and so on up to 30 s, and at the
//! next step when a peer becomes a witness that was none at any earlier attempt of the episode (at most once a second;
//! not for a relayer with no SURB, which only the timer asks again), until an answer, a lapsed verdict or
//! `set_aside_max` (after which the peer is judged afresh) ends the waiting. The waiting is counted and logged once at
//! info per episode if there is stock that is not corroborated; a relayer with no SURB is only logged at debug.
//!
//! Once a ring is marked the relayer is *confirmed*, and the pass is repeated every `REFRESH_EVERY` (and on a new
//! witness), whether or not somebody answers (a pass without a witness changes nothing): it marks and purges the rings
//! that have become corroborated since and books them like the first pass. It never clears a mark; marks go with
//! `unsilence_relayer`. A ring that is evicted and rebuilt for the same pseudonym, or folded into an admitted ring
//! between the two halves of a pass, is unmarked until the next pass.
//!
//! The pass runs on the blocking pool behind a `catch_unwind`, which only has an effect where panics unwind (the test
//! profile; a node aborts). A pass that panicked is asked for again at the next step.
//!
//! # Taking back, expiry, probes
//!
//! A confirmed set-aside ends in exactly two ways: the judge counts the peer as a witness again
//! (`AckSilenceJudge::witnesses`: fresh, and out of its silence for `2 * silence_after`), or it expires after
//! `set_aside_max` (doubled by every expiry without an answer, up to 8 x `set_aside_max`, so that a peer that is gone
//! for good costs ever fewer purge cycles). A lapsed verdict (the node went blind, or the judge dropped the peer as
//! idle) says nothing about the peer and does not end it, nor does the first answer after a silence, which may answer
//! only what was sent before the silence; that answer only makes the probes fast. An unconfirmed peer (waiting for
//! corroboration or a key id) is dropped at its first answer or a lapsed verdict. After a give-up a returning relayer
//! is reinstated by the same rule, `2 * silence_after` after its last late answer; the SURBs through it that reach the
//! head of a ring meanwhile are discarded, and the ring keeps naming it to the end of its notice window.
//!
//! A relayer judged silent again within `cooldown` of its take-back is one that answers probes and drops what it
//! relays. With the hold on, its first pass purges, as with the hold off, and only the expiry ends that set-aside: its
//! answers neither reinstate it nor make its probes fast. The expiry restarts the window, so a verdict shortly after it
//! is purged at once again, for twice as long.
//!
//! A set-aside relayer gets no SURB traffic, so it is pinged instead: the policy asks for a `Probe` when one is due,
//! and a ping is an ordinary zero-hop packet to the peer, which spends no SURB. The peer's acknowledgment is what the
//! judge sees as an answer (`AckSilenceJudge::answered_now`); the ping's own result is only logged. The judge does not
//! drop a set-aside peer as idle (`AckSilenceJudge::retain_peers`). The clocks of a set-aside (probes and lifetime)
//! start when the store is told to refuse the relayer; one that is never confirmed is dropped after `set_aside_max`.
//!
//! The pieces are kept apart so that each can be tested alone: `SetAsidePolicy` is pure and turns judge events into
//! `SetAsideAction`s with the time passed in, `AckSilenceStep` drives the judge and the policy together one tick at a
//! time, and `apply_actions` does the only I/O, on a store and two lookups it is handed.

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
    /// Set the peer aside: with the hold on, hold its SURBs (spent last, and dropped when the hold runs out); with the
    /// hold off, purge them.
    SetAside(OffchainPublicKey),
    /// As [`SetAside`](Self::SetAside), for a peer the store called uncorroborated and is asked again: one pass of the
    /// repeated kind, limited like a refresh.
    Retry(OffchainPublicKey),
    /// As [`SetAside`](Self::SetAside), but the first pass refuses and purges, as with the hold off: the peer was
    /// judged silent again inside the cooldown of its take-back, or of the expiry of such a set-aside.
    SetAsideAtOnce(OffchainPublicKey),
    /// As [`Retry`](Self::Retry), for a peer whose first pass purges ([`SetAsideAtOnce`](Self::SetAsideAtOnce)).
    RetryAtOnce(OffchainPublicKey),
    /// Spend SURBs through the peer again.
    Reinstate {
        peer: OffchainPublicKey,
        reason: ReinstateReason,
        /// How long the peer was set aside.
        set_aside_for: Duration,
    },
    /// A set-aside the store was never told about ended without being in force: the policy dropped it, and the judge is
    /// to judge the peer afresh. No store call, no reinstatement.
    Dropped(OffchainPublicKey),
    /// The store's pass is due again for a peer it refuses ([`SetAsidePolicy::refresh_due`]): rings that became
    /// corroborated since are marked and purged. Asked at every step until done ([`SetAsidePolicy::refreshed`]).
    Refresh(OffchainPublicKey),
    /// The hold is over ([`SetAsidePolicy::give_up_due`]): run a refuse pass that drops and books what the rings hold
    /// aside for the peer and what arrived since. Asked at every step until done ([`SetAsidePolicy::gave_up`]).
    GiveUp(OffchainPublicKey),
    /// A probe of the set-aside peer is due: send it a ping, and tell the policy it went
    /// ([`SetAsidePolicy::probe_sent`]). Asked again at every step until it has.
    Probe(OffchainPublicKey),
    /// The peer was judged silent inside the cooldown of its last reinstatement, with the hold off: left alone for now.
    SilentInsideCooldown(OffchainPublicKey),
}

/// Turns judge events into [`SetAsideAction`]s and holds the cooldown and the probe schedule. Pure: no I/O, time comes
/// in.
///
/// * `BecameSilent` sets the peer aside. With the hold off (`hold` zero, so a set-aside purges at the verdict), a peer
///   reinstated because it answered less than `cooldown` ago is deferred instead, and set aside at the first step after
///   the cooldown if the judge still holds it silent; an answer or a lapse of the verdict drops the deferral. With a
///   hold the cooldown defers nothing, but a verdict inside the cooldown of a take-back (or of the expiry of such a
///   set-aside) is purged by its first pass, and only the expiry ends that set-aside: a relayer that answers probes and
///   drops what it relays.
/// * A *confirmed* peer (the store refuses or holds its SURBs) is reinstated when the judge counts it as a witness
///   again (`is_witness`: fresh, and out of its silence for `2 * silence_after`), which starts the cooldown, or when it
///   has been set aside for `set_aside_max`, which does not (unless it was purged at once: see above). Its first answer
///   does not reinstate it: it may answer only what was sent before the silence. An *unconfirmed* peer (waiting for
///   corroboration or a key id) is dropped at its first answer. An answer from a merely deferred peer does not push the
///   cooldown out.
/// * `VerdictLapsed` changes nothing for a confirmed set-aside peer: it stays set aside and is probed.
/// * A confirmed peer is probed every [`FAST_PROBE_EVERY`] while it is held (hold on, not given up) and for `2 *
///   silence_after` plus a second after an answer; otherwise the first probe is due `probe_backoff_initial` after
///   confirmation and each probe sent doubles the wait up to `probe_backoff_max` (fast probes leave it where it was). A
///   probe counts as sent once the ping is queued; one that could not be queued is asked again at the next step.
/// * A set-aside whose lifetime (`set_aside_max`, doubled by every expiry without an answer, up to 8 x `set_aside_max`,
///   reset by an answer) is over ends without a cooldown. The doubling is forgotten for a peer not set aside again
///   within twice the lifetime that followed.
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
    /// Peers whose last set-aside expired without an answer (or was purged at once), and what the next lasts.
    /// Forgotten once the peer was not set aside again within twice that lifetime after the expiry.
    escalation: HashMap<OffchainPublicKey, Escalation>,
    /// When peers were last reinstated by an answer, or a no-hold set-aside of them expired; kept for `cooldown`. With
    /// the hold off it defers a verdict; with it on, a verdict inside it is purged at once.
    answered: HashMap<OffchainPublicKey, Instant>,
    /// Peers judged silent inside their cooldown, waiting for it to end.
    deferred: HashSet<OffchainPublicKey>,
}

/// What the policy keeps of a peer that is set aside.
#[derive(Debug, Clone, Copy)]
struct SetAside {
    /// When the policy set the peer aside.
    since: Instant,
    /// When the store was told to refuse the peer's SURBs ([`SetAsidePolicy::silenced`]); until then the action is
    /// asked for at every step. The lifetime and the probe schedule run from here.
    confirmed_at: Option<Instant>,
    /// How long this set-aside lasts without an answer, from `confirmed_at`.
    lifetime: Duration,
    /// When the next probe is due; meaningful once confirmed.
    next_probe: Instant,
    /// The wait after the next probe that is sent.
    backoff: Duration,
    /// When the store is asked again while the peer is waiting for corroboration ([`SetAsidePolicy::uncorroborated`]);
    /// otherwise the action is asked for at every step until the store has refused the peer.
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
    /// The peer was judged silent again inside the cooldown of its take-back, or of the expiry of such a set-aside:
    /// the first pass purges, and only the expiry ends the set-aside, never an answer.
    no_hold: bool,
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
            no_hold: false,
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

/// The wait between probes while a relayer is held, and after it answered until the judge counts it as a witness: it
/// can be fresh only if probed.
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

    fn set_aside_now(&mut self, peer: OffchainPublicKey, now: Instant, no_hold: bool) {
        let lifetime = self.escalation.get(&peer).map_or(self.set_aside_max, |e| e.lifetime);
        let mut state = SetAside::new(now, self.probe_backoff_initial, lifetime);
        state.no_hold = no_hold;
        self.set_aside.insert(peer, state);
    }

    /// Records that the store now refuses the SURBs of `peer`, as of `now`; its lifetime and probe schedule start here.
    /// Only the first confirmation counts.
    pub fn silenced(&mut self, peer: &OffchainPublicKey, now: Instant) {
        let initial = self.probe_backoff_initial;
        let held = !self.hold.is_zero();
        if let Some(state) = self.set_aside.get_mut(peer)
            && state.confirmed_at.is_none()
        {
            state.confirmed_at = Some(now);
            // The first pass of a no-hold set-aside purged: nothing is held, so nothing is given up later.
            state.given_up = state.no_hold;
            state.next_probe = now
                + if held && !state.no_hold {
                    FAST_PROBE_EVERY
                } else {
                    initial
                };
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

    /// The confirmed peers whose hold is over at `now` (`hold` after confirmation) and that are not given up yet,
    /// oldest confirmation first; none with the hold off.
    pub fn give_up_due(&self, now: Instant) -> Vec<OffchainPublicKey> {
        if self.hold.is_zero() {
            return Vec::new();
        }
        let mut due = self
            .set_aside
            .iter()
            .filter_map(|(peer, state)| {
                state
                    .confirmed_at
                    .filter(|at| !state.given_up && now.saturating_duration_since(*at) >= self.hold)
                    .map(|at| (at, *peer))
            })
            .collect::<Vec<_>>();
        due.sort_by_key(|(at, _)| *at);
        due.into_iter().map(|(_, peer)| peer).collect()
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

    /// Has the store asked at the next step: a waiting peer now instead of at its next retry, a confirmed one gets its
    /// pass repeated. For a new witness; the caller rate limits it.
    pub fn retry_now(&mut self, peer: &OffchainPublicKey, now: Instant) {
        if let Some(state) = self.set_aside.get_mut(peer) {
            if state.confirmed_at.is_some() {
                state.next_refresh = state.next_refresh.min(now);
            } else {
                state.retry_at = state.retry_at.min(now);
            }
        }
    }

    /// Records that the store did not set `peer` aside, no other first relayer of its stock answering: the peer is
    /// *waiting* (nothing refused, probed or booked). The store is asked again after 1 s, doubling up to 30 s, until an
    /// answer, a lapsed verdict or `set_aside_max`. Returns whether this starts a waiting episode (logged once).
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
        // A peer the store never refused has nothing to reinstate and starts no cooldown.
        confirmed_at?;
        self.answered.insert(*peer, now);
        self.escalation.remove(peer);
        Some(SetAsideAction::Reinstate {
            peer: *peer,
            reason: ReinstateReason::Answered,
            set_aside_for: now.saturating_duration_since(since),
        })
    }

    /// Records that a probe ping to `peer` was queued at `now`: the next one is due after a doubled wait.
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

    /// Whether the peer is probed every [`FAST_PROBE_EVERY`]: while held and not given up, and after an answer until it
    /// can be a witness.
    fn probes_fast(state: &SetAside, hold_on: bool, now: Instant) -> bool {
        (hold_on && !state.given_up) || state.fast_until.is_some_and(|until| now < until)
    }

    /// Processes the events of one tick, and returns what to do.
    ///
    /// `is_silent` tells whether the judge still holds a verdict on a peer (it decides about deferred peers whose
    /// cooldown ended); `answered_now` whether it saw the peer answer at this tick; `is_witness` whether it counts the
    /// peer as a witness ([`AckSilenceJudge::witnesses`]), which reinstates a confirmed peer.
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
                    // With the hold off the cooldown defers the set-aside. With it on, a verdict inside the cooldown of
                    // a take-back skips the hold: a relayer that answers probes and drops what it
                    // relays would cycle.
                    let in_cooldown = self.in_cooldown(peer, now);
                    if self.hold.is_zero() && in_cooldown {
                        self.deferred.insert(*peer);
                        actions.push(SetAsideAction::SilentInsideCooldown(*peer));
                    } else {
                        self.set_aside_now(*peer, now, in_cooldown);
                        actions.push(if in_cooldown {
                            SetAsideAction::SetAsideAtOnce(*peer)
                        } else {
                            SetAsideAction::SetAside(*peer)
                        });
                    }
                }
                AckSilenceEvent::AnsweringAgain { peer, .. } => {
                    self.deferred.remove(peer);
                    if self
                        .set_aside
                        .get(peer)
                        .is_some_and(|state| state.confirmed_at.is_none())
                    {
                        actions.extend(self.reinstate_answered(peer, now));
                    }
                }
                // The verdict is gone, and with it what a deferral or an unconfirmed peer waited for. A set-aside peer
                // the store refuses stays so.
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

        // An answer with no verdict standing drops an unconfirmed peer; a confirmed one only makes the probes fast
        // until it is a witness.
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
                if state.no_hold {
                    continue;
                }
                state.fast_until = Some(now + quiet + FAST_PROBE_EVERY);
                if !fast_before {
                    state.next_probe = state.next_probe.min(now + FAST_PROBE_EVERY);
                }
            }
        }
        let witnesses = self
            .set_aside
            .iter()
            .filter(|(peer, state)| state.confirmed_at.is_some() && !state.no_hold && is_witness(peer))
            .map(|(peer, _)| *peer)
            .collect::<Vec<_>>();
        for peer in witnesses {
            actions.extend(self.reinstate_answered(&peer, now));
        }

        // An unconfirmed set-aside older than `set_aside_max` is dropped silently: no escalation, no reinstatement.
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
                no_hold,
                ..
            }) = self.set_aside.remove(&peer)
            {
                // Back inside the window: a verdict shortly after is purged at once again, with the escalated lifetime.
                if no_hold {
                    self.answered.insert(peer, now);
                }
                // Expiring un-silences while the peer may still be dead: the next set-aside lasts twice as long.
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
                self.set_aside_now(peer, now, false);
                actions.push(SetAsideAction::SetAside(peer));
            }
        }

        // The store is told again about the peers it was not told about yet: at every step while it has no key id
        // for them, on the retry schedule once it has said they are not corroborated.
        for (peer, state) in &self.set_aside {
            if state.confirmed_at.is_none()
                && now >= state.retry_at
                && !actions.contains(&SetAsideAction::SetAside(*peer))
                && !actions.contains(&SetAsideAction::SetAsideAtOnce(*peer))
            {
                actions.push(match (state.waiting, state.no_hold) {
                    (true, true) => SetAsideAction::RetryAtOnce(*peer),
                    (true, false) => SetAsideAction::Retry(*peer),
                    (false, true) => SetAsideAction::SetAsideAtOnce(*peer),
                    (false, false) => SetAsideAction::SetAside(*peer),
                });
            }
        }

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
    /// What the store was asked about each peer set aside or waiting in the episode: a witness that was none at any
    /// earlier attempt is a reason to try again at once. Dropped with the episode, so bounded by the peers the policy
    /// holds.
    attempted: HashMap<OffchainPublicKey, Attempts>,
    /// When a waiting episode was last counted and logged, kept for `set_aside_max` so that an episode that restarts
    /// within it counts once.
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

    /// The peers whose answers vouch for a stock at the tick just fed: the judge's witnesses
    /// ([`AckSilenceJudge::witnesses`]) less the peers set aside or waiting. Empty when the detector does not act.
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
            // A peer that became a witness since the last attempt is a reason to try again at once (at most once a
            // second per relayer).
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
                // The same test decides whose SURBs are spent again and whose word counts for purging others.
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
        // Repeated whether or not somebody answers: a pass without a witness changes nothing. Only one repeated pass
        // runs per tick, so the give-ups go first: refreshes and retries must not push one past its hold.
        if let Some(policy) = self.policy.as_ref() {
            let give_up = policy.give_up_due(now);
            actions.extend(
                policy
                    .refresh_due(now)
                    .into_iter()
                    .filter(|peer| !give_up.contains(peer))
                    .map(SetAsideAction::Refresh),
            );
            actions.splice(0..0, give_up.into_iter().map(SetAsideAction::GiveUp));
        }
        // An episode that ended with an answer is over: the next is counted again. After a lapse, a drop or a re-judge
        // it stays counted for `set_aside_max`.
        let judge = &self.judge;
        self.counted.retain(|peer, _| !judge.answered_now(peer));
        // A peer that expired or was dropped unconfirmed is judged afresh; a verdict left standing would never be
        // emitted again.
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

    /// Reports what [`apply_actions`] did so that the schedule moves on. Returns how many peers with stock began
    /// waiting for corroboration (counted and logged once per episode).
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

/// What [`apply_actions`] remembers between calls: the key id each peer was silenced by (a reinstatement un-silences by
/// it), and when a missing key id was last logged.
#[derive(Debug, Default)]
pub struct SilencedIds {
    ids: HashMap<OffchainPublicKey, HoprKeyIdent>,
    unresolved_logged: HashMap<OffchainPublicKey, Instant>,
    /// Whether the first pass of a set-aside holds the SURBs (`hold` is not zero) instead of dropping them.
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
    /// The peers a probe ping was queued for.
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
/// [`SurbStore::set_aside_relayer`], by `stance`).
///
/// The `catch_unwind` guard on the await only has an effect where panics unwind (tests); a node aborts.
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

/// The store's pass for a set-aside: offloaded, and inline if the pool refuses it. `None` if it panicked and the panic
/// was caught (see [`offload_set_aside`]): nothing was booked, though rings it visited may be purged or held, and
/// marked, already; the policy asks again at the next step.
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
/// race left behind lives one refresh interval at most.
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

/// Applies the actions to the SURB store and the Sessions, and returns what was done ([`Applied`]).
///
/// `key_to_id` maps a peer to the identifier its SURBs carry as first relayer (a peer it does not know is left for the
/// next step); `answering` holds the peers whose answers vouch for a stock, mapped the same way; `silenced_ids` the
/// identifier each peer was silenced by, which a reinstatement un-silences by; `ping` queues a probe ping and says
/// whether it was accepted; `book_evicted` books dropped SURBs as evicted in the pseudonym's Session and says whether
/// there was one.
///
/// A set-aside is one pass over every ring, on the blocking pool. With the hold on, the passes before the give-up
/// *hold* the SURBs, spent last and **unbooked**; [`SetAsideAction::GiveUp`] runs the *refuse* pass that drops and
/// books them, and [`SetAsideAction::Reinstate`] returns held SURBs to service. A ring is marked, and the relayer
/// refused there, only at the end of the pass and only if the ring is corroborated.
///
/// The first pass of a verdict ([`SetAsideAction::SetAside`], [`SetAsideAction::SetAsideAtOnce`]) always runs, so that
/// the peer is confirmed in the tick of its verdict. Of the repeated passes ([`SetAsideAction::Refresh`],
/// [`SetAsideAction::GiveUp`] and [`SetAsideAction::Retry`], [`SetAsideAction::RetryAtOnce`]) at most one runs per
/// call, the first in the list that has a key id; the others stay due and are asked for again at the next steps. A step
/// lists give-ups first (oldest confirmation first), then retries and refreshes. Take-backs are not limited.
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
    // At most one repeated store pass per call (first passes and take-backs apart): the others are asked for again at
    // the next steps.
    let mut passes = 0;
    for action in actions {
        match action {
            SetAsideAction::SetAside(peer)
            | SetAsideAction::SetAsideAtOnce(peer)
            | SetAsideAction::Retry(peer)
            | SetAsideAction::RetryAtOnce(peer) => {
                let Some(relayer) = silenced_ids.get(peer).copied().or_else(|| key_to_id(peer)) else {
                    // Asked again at every tick until the mapping appears: said once, then once a minute.
                    if silenced_ids.should_log_unresolved(peer, now) {
                        tracing::debug!(target: LOG_TARGET, %peer, "return relayer has no key id, not set aside");
                    }
                    continue;
                };
                silenced_ids.unresolved_logged.remove(peer);
                if matches!(action, SetAsideAction::Retry(_) | SetAsideAction::RetryAtOnce(_)) {
                    if passes > 0 {
                        continue;
                    }
                    passes += 1;
                }
                let at_once = matches!(
                    action,
                    SetAsideAction::SetAsideAtOnce(_) | SetAsideAction::RetryAtOnce(_)
                );
                let answering_ids = answering_key_ids(answering, peer, relayer, &key_to_id);
                let stance = if at_once {
                    SetAsideStance::Refuse
                } else {
                    silenced_ids.stance_of(peer)
                };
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
                if at_once {
                    // Nothing is held: the later passes refuse too.
                    silenced_ids.given_up.insert(*peer);
                }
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
                if passes > 0 {
                    continue;
                }
                passes += 1;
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

/// Sends probe pings without waiting for them: the request goes into the node's manual ping channel with `try_send`,
/// and the results are collected on later ticks and only logged, at debug (the peer's acknowledgment is what counts).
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
        tracing::debug!(target: LOG_TARGET, %peer, "return relayer probe queued");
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
        SetAsidePolicy::new(&ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        })
    }

    /// A policy with the hold off: probes follow the doubling back-off from the first (the hold probes every second).
    fn policy_hold_off() -> SetAsidePolicy {
        SetAsidePolicy::new(&ReturnRelayerSilenceConfig {
            set_aside: true,
            hold: Duration::ZERO,
            ..Default::default()
        })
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
        let actions = policy.step(now, events, |_| silent, |_| answered, |_| answered);
        for action in &actions {
            if let SetAsideAction::SetAside(peer)
            | SetAsideAction::SetAsideAtOnce(peer)
            | SetAsideAction::Retry(peer)
            | SetAsideAction::RetryAtOnce(peer) = action
            {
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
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
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(13_000), &[silent(a)], true, false)
        );
    }

    #[test]
    fn a_blind_lapse_keeps_the_peer_set_aside_and_the_probes_continue() {
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + ms(2000), &[answering(a)], false, true);

        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(12_000), &[silent(a)], true, false)
        );
        assert!(!policy.is_set_aside(&a));

        assert!(step(&mut policy, t0 + ms(31_000), &[], true, false).is_empty());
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
        let at = |secs: f64| t0 + Duration::from_secs_f64(secs);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, at(0.0), &[silent(a)], true, false)
        );
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, Duration::from_secs(5))],
            step(&mut policy, at(5.0), &[answering(a)], false, true)
        );
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, at(7.5), &[silent(a)], true, false)
        );
        // t25: one ack lifts the verdict: the deferral goes, the cooldown does not restart.
        assert!(step(&mut policy, at(25.0), &[answering(a)], false, true).is_empty());
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, at(27.5), &[silent(a)], true, false)
        );
        assert!(step(&mut policy, at(34.75), &[], true, false).is_empty());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, at(35.0), &[], true, false)
        );
    }

    #[test]
    fn a_deferred_peer_whose_verdict_lapsed_is_not_set_aside_when_the_cooldown_ends() {
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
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

        let b = peer();
        step(&mut policy, t0 + ms(41_000), &[silent(b)], true, false);
        step(&mut policy, t0 + ms(42_000), &[answering(b)], false, true);
        step(&mut policy, t0 + ms(45_000), &[silent(b)], true, false);
        assert!(step(&mut policy, t0 + ms(72_000), &[], false, false).is_empty());
        assert!(!policy.is_set_aside(&b));
    }

    #[test]
    fn the_cooldown_boundary_is_exclusive_and_peers_are_independent() {
        let (mut policy, t0, a, b) = (policy_hold_off(), Instant::now(), peer(), peer());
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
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
        let (mut policy, t0, a, b) = (policy_hold_off(), Instant::now(), peer(), peer());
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

    /// The ids, in pop order, of what `find_surb` hands out until the pseudonym runs dry.
    fn pop_ids(store: &MemorySurbStore, pseudonym: HoprPseudonym) -> Vec<u8> {
        std::iter::from_fn(|| store.find_surb(SurbMatcher::Pseudonym(pseudonym)))
            .map(|found| found.sender_id.surb_id()[0])
            .collect()
    }

    /// As [`surb_via`] (two hops), carrying the PIX share of SSA `ssa_index` (non-zero), as the store's own fixture
    /// does.
    fn surb_share(first_relayer: HoprKeyIdent, ssa_index: u32) -> anyhow::Result<HoprSurb> {
        use hopr_api::types::primitive::prelude::BytesRepresentable;
        use hopr_crypto_packet::prelude::HoprEncryptedPartialSsaShare;

        let mut bytes = surb_via(first_relayer, 2)?.into_boxed().into_vec();
        let share_at = HoprSurb::SIZE - 1 - HoprEncryptedPartialSsaShare::SIZE;
        bytes[share_at..share_at + 4].copy_from_slice(&ssa_index.max(1).to_be_bytes());
        let surb = HoprSurb::try_from(bytes.as_slice())?;
        assert!(
            !surb.additional_data_receiver.encrypted_partial_ssa_share().is_empty(),
            "fixture: a share"
        );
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
                step: AckSilenceStep::new(ReturnRelayerSilenceConfig {
                    hold: Duration::ZERO,
                    ..cfg
                }),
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

        /// One tick, applying the actions with the booking of the Session manager and the node's ping sink (a ping is
        /// one more packet sent to the peer, seen at the next tick).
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

        /// Ticks with `traffic` until the peer is reinstated (at most 40 s); returns the ticks taken and the actions of
        /// the last.
        async fn tick_until_reinstated(&mut self, traffic: Traffic) -> anyhow::Result<(usize, Vec<SetAsideAction>)> {
            for n in 1..=160 {
                let (_, actions) = self.tick(traffic).await;
                if actions.iter().any(|a| matches!(a, SetAsideAction::Reinstate { .. })) {
                    return Ok((n, actions));
                }
            }
            anyhow::bail!("the peer was never reinstated")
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
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let (a, b, unknown) = (
            HoprPseudonym::random(),
            HoprPseudonym::random(),
            HoprPseudonym::random(),
        );
        world.fill(a, 5, 3)?;
        world.fill(b, 2, 0)?;
        world.store.admit(&unknown, 100);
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
        // `b` has no witness, so it is not purged.
        assert_eq!(2, world.held(&b));
        assert_eq!(
            world.held(&a),
            world.level(&a),
            "the level the Session reports is what the store holds"
        );
        assert_eq!(world.held(&b), world.level(&b));
        assert_eq!(0, world.store.take_discarded_surbs(&a).total());
        assert_eq!(0, world.store.take_discarded_surbs(&b).total());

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
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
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
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let dead_id = world.dead_id();
        world.run_until_set_aside().await?;
        world.store.invalidate_relayer(&dead_id);

        let answering = Traffic {
            dead_acks: 1,
            ..SET_ASIDE
        };
        let (_, first) = world.tick(answering).await;
        assert!(!first.iter().any(|a| matches!(a, SetAsideAction::Reinstate { .. })));
        let (_, actions) = world.tick_until_reinstated(answering).await?;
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
        assert!(
            world.store.is_relayer_invalidated(&dead_id),
            "the closed channel stays closed"
        );
        Ok(())
    }

    /// The ping's acknowledgment is the only signal after the set-aside, and does not reinstate the peer by itself:
    /// that takes the judge counting the peer as a witness, `2 * silence_after` later.
    #[tokio::test]
    async fn a_set_aside_peer_is_pinged_and_is_reinstated_when_its_answers_make_it_a_witness_not_at_the_first()
    -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;
        let sent_when_set_aside = world.totals[0].1;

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

        world.tick(SET_ASIDE).await;
        assert!(world.reinstates.is_empty() && world.store.is_relayer_silenced(&dead_id));
        let answering = Traffic {
            dead_acks: 1000,
            ..SET_ASIDE
        };
        let (_, actions) = world.tick(answering).await;
        assert!(world.step.judge().answered_now(&dead));
        assert!(!actions.iter().any(|a| matches!(a, SetAsideAction::Reinstate { .. })));
        assert!(world.store.is_relayer_silenced(&dead_id));
        let (ticks, actions) = world.tick_until_reinstated(answering).await?;
        assert_eq!(
            1,
            actions
                .iter()
                .filter(|a| matches!(a, SetAsideAction::Reinstate { .. }))
                .count(),
            "one action"
        );
        assert!(
            (15..=17).contains(&(ticks + 1)),
            "after 2 * silence_after of answers: {ticks}"
        );
        assert_eq!(vec![ReinstateReason::Answered], world.reinstates);
        assert!(!world.store.is_relayer_silenced(&dead_id));
        Ok(())
    }

    /// An idle node goes blind every few seconds. The verdict lapses; the set-aside does not, and the pings go on.
    #[tokio::test]
    async fn a_blind_node_keeps_the_relayer_set_aside_and_the_purge_is_booked_once() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let (dead, dead_id) = (world.dead(), world.dead_id());
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 6, 2)?;
        world.run_until_set_aside().await?;
        let booked = world.estimators[&pseudonym].evicted.load(Ordering::Relaxed);
        assert_eq!(6, booked);

        for _ in 0..24 {
            world.tick(IDLE).await;
        }
        assert_eq!(vec![LapseReason::Blind], world.lapses);
        assert!(world.reinstates.is_empty(), "a lapse reinstates nobody");
        assert!(world.store.is_relayer_silenced(&dead_id));
        assert!(world.step.policy().is_some_and(|p| p.is_set_aside(&dead)));
        assert!(world.pings.len() >= 2, "the pings go on: {:?}", world.pings.len());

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

        let (_, actions) = world
            .tick_until_reinstated(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await?;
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

    /// With no probe able to go out the peer's totals stand still longer than the idle retention; the judge does not
    /// drop a set-aside peer, so a late answer is still seen.
    #[tokio::test]
    async fn a_set_aside_peer_is_not_dropped_as_idle_and_its_late_answer_is_seen() -> anyhow::Result<()> {
        // A channel of one that nobody empties: the first ping fills it, the later ones cannot be sent.
        let mut world = World::with_ping_channel(
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
            1,
            false,
        );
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

        assert!(world.ping_rx.try_recv().is_ok());
        let before = world.totals[0].1;
        world.tick(IDLE).await;
        assert_eq!(
            before + 1,
            world.totals[0].1,
            "the retry is not delayed by the failed attempts"
        );

        let answering = Traffic { dead_acks: 1, ..IDLE };
        world.tick(answering).await;
        assert!(world.step.judge().answered_now(&dead));
        assert!(world.reinstates.is_empty());
        let (_, actions) = world.tick_until_reinstated(answering).await?;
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
            set_aside: true,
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

        // A relayer with no stock is not set aside, hence the new stock.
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

    /// The escalation of a peer not set aside again within twice its lifetime after an expiry is forgotten, which
    /// bounds the memory.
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
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
        let t1 = t0 + secs(15);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t1, &[], |_| true, |_| false, |_| false)
        );
        policy.silenced(&a, t1);
        assert!(
            policy
                .step(t1 + ms(1999), &[], |_| true, |_| false, |_| false)
                .is_empty()
        );
        assert_eq!(
            vec![SetAsideAction::Probe(a)],
            policy.step(t1 + ms(2000), &[], |_| true, |_| false, |_| false),
            "exactly the first back-off after the confirmation"
        );
        policy.silenced(&a, t1 + secs(100));
        // The lifetime is measured from the confirmation: not expired 600 s after the verdict ...
        assert!(without_probes(policy.step(t0 + secs(600), &[], |_| true, |_| false, |_| false)).is_empty());
        // ... but 600 s after the confirmation.
        assert!(without_probes(policy.step(t1 + secs(600) - ms(1), &[], |_| true, |_| false, |_| false)).is_empty());
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, secs(600))],
            without_probes(policy.step(t1 + secs(600), &[], |_| true, |_| false, |_| false))
        );
    }

    /// A set-aside the store never heard of (no key id for its whole life) is dropped after `set_aside_max` without
    /// a reinstatement, an escalation or a cooldown.
    #[test]
    fn an_unconfirmed_set_aside_is_dropped_silently_after_set_aside_max() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(599), &[], |_| true, |_| false, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::Dropped(a)],
            policy.step(t0 + secs(600), &[], |_| true, |_| false, |_| false)
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty(), "no escalation");
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(601), &[silent(a)], |_| true, |_| false, |_| false)
        );
    }

    #[test]
    fn an_answer_from_a_peer_that_was_never_confirmed_just_drops_it() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        assert!(
            policy
                .step(t0 + secs(5), &[answering(a)], |_| false, |_| true, |_| true)
                .is_empty(),
            "nothing to reinstate"
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(6), &[silent(a)], |_| true, |_| false, |_| false)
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
        assert!(ids.should_log_unresolved(&a, t0 + secs(300)));
        assert_eq!(1, ids.unresolved_logged.len());
    }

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

        fn unsilence_relayer(&self, relayer: &HoprKeyIdent) -> Vec<ReturnedSurbs> {
            self.0.unsilence_relayer(relayer)
        }
    }

    /// Where panics unwind (the test profile), a panic in the pass does not reach the caller: nothing is booked, the
    /// relayer is not marked and the policy keeps asking. Compiled only there (`-Z panic-abort-tests` in the
    /// nightly job).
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

        let (mut policy, t0) = (policy(), Instant::now());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false)
        );
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + ms(250), &[], |_| true, |_| false, |_| false)
        );
    }

    /// The relayer is not refused while the pass runs, and is marked by it: a relayer that is not corroborated must
    /// not be refused, not even for a moment.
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
            |store: MemorySurbStore, relayer, answering, _stance| {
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

    /// Several repeated passes are due in one tick: one runs, in order, and the others stay due for the next steps.
    /// Take-backs and a peer without a key id use none up.
    #[tokio::test]
    async fn one_repeated_store_pass_runs_per_call_in_order() {
        let (mut policy, t0) = (policy(), Instant::now());
        let (a, b, c, d, e) = (peer(), peer(), peer(), peer(), peer());
        let mut ids = SilencedIds::default();
        for (n, peer) in [a, b, c, d].into_iter().enumerate() {
            ids.ids.insert(peer, HoprKeyIdent::from(n as u32 + 1));
        }
        for peer in [a, b, c] {
            step(&mut policy, t0, &[silent(peer)], true, false);
        }
        let passes = std::sync::atomic::AtomicUsize::new(0);
        let later = t0 + REFRESH_EVERY;
        let applied = apply_actions_with(
            &[
                SetAsideAction::Reinstate {
                    peer: d,
                    reason: ReinstateReason::Answered,
                    set_aside_for: ms(1),
                },
                SetAsideAction::SetAside(e),
                SetAsideAction::Refresh(a),
                SetAsideAction::Refresh(b),
                SetAsideAction::GiveUp(c),
            ],
            later,
            &MemorySurbStore::default(),
            |p| (*p != e).then(|| HoprKeyIdent::from(9u32)),
            &HashSet::new(),
            &mut ids,
            |_, _| true,
            &mut |_| false,
            |_, _, _, _| {
                passes.fetch_add(1, Ordering::Relaxed);
                async { Offloaded::Done(SetAsideOutcome::Uncorroborated { stock_rings: 0 }) }
            },
        )
        .await;
        assert_eq!(None, ids.get(&d), "the take-back ran");
        assert_eq!(
            1,
            passes.load(Ordering::Relaxed),
            "the unresolved peer and the take-back use none up"
        );
        assert_eq!(vec![a], applied.refreshed);
        assert!(applied.gave_up.is_empty());

        // The others are asked for again at the next step.
        policy.refreshed(&a, later);
        let refresh_due = policy.refresh_due(later);
        assert!(refresh_due.contains(&b) && !refresh_due.contains(&a));
        assert_eq!(
            HashSet::from([a, b, c]),
            policy.give_up_due(later).into_iter().collect()
        );
    }

    #[test]
    fn give_ups_due_together_come_oldest_confirmation_first() {
        let (mut policy, t0) = (policy(), Instant::now());
        let peers = [peer(), peer(), peer(), peer()];
        for (n, peer) in peers.iter().enumerate() {
            policy.step(t0, &[silent(*peer)], |_| true, |_| false, |_| false);
            policy.silenced(peer, t0 + ms(100 * (3 - n as u64)));
        }
        let due = policy.give_up_due(t0 + ms(100) + policy.hold + ms(300));
        assert_eq!(vec![peers[3], peers[2], peers[1], peers[0]], due);
    }

    /// A give-up that is due takes the tick's one repeated pass, ahead of due retries and refreshes.
    #[tokio::test]
    async fn a_hold_that_ran_out_takes_the_repeated_pass_ahead_of_due_refreshes_and_retries() -> anyhow::Result<()> {
        let mut step = AckSilenceStep::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let (t0, a, b, c) = (Instant::now(), peer(), peer(), peer());
        let policy = step.policy.as_mut().context("policy")?;
        let hold = policy.hold;
        for peer in [a, b, c] {
            policy.step(t0, &[silent(peer)], |_| true, |_| false, |_| false);
        }
        // a is held, b was given up (its refresh is due with the hold), c waits for corroboration.
        policy.silenced(&a, t0);
        policy.silenced(&b, t0);
        policy.gave_up(&b);
        policy.uncorroborated(&c, t0 + hold - ms(1000));
        let (_, actions) = step.tick(t0 + hold, []);
        assert!(
            matches!(actions.first(), Some(SetAsideAction::GiveUp(peer)) if *peer == a),
            "{actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SetAsideAction::Refresh(_) | SetAsideAction::Retry(_)))
        );

        let mut ids = SilencedIds::default();
        for (n, peer) in [a, b, c].into_iter().enumerate() {
            ids.ids.insert(peer, HoprKeyIdent::from(n as u32 + 1));
        }
        let passes = std::sync::atomic::AtomicUsize::new(0);
        let applied = apply_actions_with(
            &actions,
            t0 + hold,
            &MemorySurbStore::default(),
            |_| Some(HoprKeyIdent::from(9u32)),
            &HashSet::new(),
            &mut ids,
            |_, _| true,
            &mut |_| false,
            |_, _, _, _| {
                passes.fetch_add(1, Ordering::Relaxed);
                async {
                    Offloaded::Done(SetAsideOutcome::SetAside {
                        purged: Vec::new(),
                        held: Vec::new(),
                        marked_rings: 1,
                        kept_rings: 0,
                    })
                }
            },
        )
        .await;
        assert_eq!(1, passes.load(Ordering::Relaxed));
        assert_eq!(vec![a], applied.gave_up);
        assert!(applied.refreshed.is_empty());
        Ok(())
    }

    /// `apply_actions_with` on an empty store, every pass counted into `passes` and found uncorroborated.
    async fn run_counting(
        actions: &[SetAsideAction],
        ids: &mut SilencedIds,
        passes: &std::sync::atomic::AtomicUsize,
    ) -> Applied {
        apply_actions_with(
            actions,
            Instant::now(),
            &MemorySurbStore::default(),
            |_| Some(HoprKeyIdent::from(9u32)),
            &HashSet::new(),
            ids,
            |_, _| true,
            &mut |_| false,
            |_, _, _, _| {
                passes.fetch_add(1, Ordering::Relaxed);
                async { Offloaded::Done(SetAsideOutcome::Uncorroborated { stock_rings: 0 }) }
            },
        )
        .await
    }

    /// The first passes of verdicts are not limited; the retries and the other repeated passes take one turn per call.
    #[tokio::test]
    async fn the_first_passes_of_verdicts_all_run_and_the_retries_wait_their_turn() {
        let (a, b, c, d, e) = (peer(), peer(), peer(), peer(), peer());
        let mut ids = SilencedIds::default();
        ids.ids.insert(c, HoprKeyIdent::from(3u32));
        let passes = std::sync::atomic::AtomicUsize::new(0);
        let applied = run_counting(
            &[SetAsideAction::SetAside(a), SetAsideAction::SetAside(b)],
            &mut ids,
            &passes,
        )
        .await;
        assert_eq!(2, passes.load(Ordering::Relaxed), "both first passes ran");
        assert_eq!(2, applied.uncorroborated.len());

        passes.store(0, Ordering::Relaxed);
        let actions = [
            SetAsideAction::Retry(a),
            SetAsideAction::Retry(b),
            SetAsideAction::Refresh(c),
            SetAsideAction::SetAside(d),
            SetAsideAction::SetAside(e),
        ];
        run_counting(&actions, &mut ids, &passes).await;
        assert_eq!(
            3,
            passes.load(Ordering::Relaxed),
            "one repeated pass, and two first passes"
        );
    }

    /// Two peers that were waiting for corroboration, answered (the policy drops them without an action) and are judged
    /// silent again soon after get a first pass each, and both run in the tick.
    #[tokio::test]
    async fn two_waiting_peers_that_answered_and_are_judged_again_both_get_their_first_pass() {
        let (mut policy, t0, a, b) = (policy(), Instant::now(), peer(), peer());
        policy.step(t0, &[silent(a), silent(b)], |_| true, |_| false, |_| false);
        policy.uncorroborated(&a, t0);
        policy.uncorroborated(&b, t0);
        policy.step(
            t0 + ms(500),
            &[answering(a), answering(b)],
            |_| false,
            |_| true,
            |_| false,
        );
        assert!(!policy.is_set_aside(&a) && !policy.is_set_aside(&b));

        let actions = policy.step(t0 + secs(20), &[silent(a), silent(b)], |_| true, |_| false, |_| false);
        assert_eq!(2, actions.len());
        assert!(
            actions
                .iter()
                .all(|action| matches!(action, SetAsideAction::SetAside(_)))
        );
        let passes = std::sync::atomic::AtomicUsize::new(0);
        run_counting(&actions, &mut SilencedIds::default(), &passes).await;
        assert_eq!(2, passes.load(Ordering::Relaxed));
    }

    type Recorded<T> = parking_lot::Mutex<Vec<T>>;

    /// `apply_actions_with` on a real store with the real passes, recording each pass's stance and each booking. `a`
    /// maps to `dead`, anything else to `alive`; `b` is the answering peer.
    async fn run_recording(
        actions: &[SetAsideAction],
        ids: &mut SilencedIds,
        store: &MemorySurbStore,
        (a, b): (OffchainPublicKey, OffchainPublicKey),
        (dead, alive): (HoprKeyIdent, HoprKeyIdent),
        (stances, booked): (&Recorded<SetAsideStance>, &Recorded<(HoprPseudonym, u64)>),
    ) -> Applied {
        apply_actions_with(
            actions,
            Instant::now(),
            store,
            |p| Some(if *p == a { dead } else { alive }),
            &HashSet::from([b]),
            ids,
            |pseudonym, count| {
                booked.lock().push((*pseudonym, count));
                true
            },
            &mut |_| false,
            |store: MemorySurbStore, relayer, answering, stance| {
                stances.lock().push(stance);
                async move {
                    Offloaded::Done(match stance {
                        SetAsideStance::Hold => store.hold_relayer_aside(&relayer, &answering),
                        SetAsideStance::Refuse => store.set_aside_relayer(&relayer, &answering),
                    })
                }
            },
        )
        .await
    }

    /// A peer purged at once is passed to the store as a refuse pass even with the hold on: nothing is held, the purge
    /// is booked, and the later passes for it refuse too.
    #[tokio::test]
    async fn a_set_aside_at_once_refuses_on_its_first_pass_and_its_refreshes_refuse_too() -> anyhow::Result<()> {
        let (a, b) = (peer(), peer());
        let (dead, alive) = (HoprKeyIdent::from(7u32), HoprKeyIdent::from(8u32));
        let (first, second) = (HoprPseudonym::random(), HoprPseudonym::random());
        let store = MemorySurbStore::default();
        store.admit(&first, 100);
        store.insert_surbs(
            first,
            vec![
                ([1u8; 8], surb_via(dead, 2)?),
                ([2u8; 8], surb_via(dead, 2)?),
                ([3u8; 8], surb_via(alive, 2)?),
            ],
        );
        let stances = parking_lot::Mutex::new(Vec::new());
        let booked = parking_lot::Mutex::new(Vec::new());
        let mut ids = SilencedIds::with_hold(true);
        let applied = run_recording(
            &[SetAsideAction::SetAsideAtOnce(a)],
            &mut ids,
            &store,
            (a, b),
            (dead, alive),
            (&stances, &booked),
        )
        .await;
        assert_eq!(vec![a], applied.silenced);
        assert_eq!(vec![SetAsideStance::Refuse], *stances.lock());
        assert_eq!(vec![(first, 2)], *booked.lock(), "the purge is booked");
        assert_eq!(Some((0, 0)), store.held_lens(&first), "nothing is held");
        assert!(store.is_relayer_silenced(&dead));
        assert!(ids.given_up.contains(&a));

        // A ring that became corroborated since is refused and booked by the refresh.
        store.admit(&second, 100);
        store.insert_surbs(
            second,
            vec![([4u8; 8], surb_via(dead, 2)?), ([5u8; 8], surb_via(alive, 2)?)],
        );
        run_recording(
            &[SetAsideAction::Refresh(a)],
            &mut ids,
            &store,
            (a, b),
            (dead, alive),
            (&stances, &booked),
        )
        .await;
        assert_eq!(vec![SetAsideStance::Refuse, SetAsideStance::Refuse], *stances.lock());
        assert_eq!(Some((0, 0)), store.held_lens(&second));
        assert_eq!(vec![(first, 2), (second, 1)], *booked.lock());
        Ok(())
    }

    /// A pool that refuses the task (`QueueFull`, not provokable from one test) is stood in for by a refusing offload:
    /// the purge runs inline and is booked.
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
        let booked = parking_lot::Mutex::new(Vec::new());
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
                booked.lock().push((*pseudonym, count));
                true
            },
            &mut |_| false,
            |_, _, _, _| async { Offloaded::Refused("queue full".into()) },
        )
        .await;
        assert_eq!(vec![a], applied.silenced);
        assert_eq!(vec![(pseudonym, 1)], *booked.lock());
        assert_eq!(Some((0, 1)), store.tier_lens(&pseudonym));
        Ok(())
    }

    /// No key id at the verdict: the peer stays set aside and is asked again every tick; once the mapping appears it is
    /// silenced and booked. Its reinstatement un-silences by the id taken then, though the mapping is gone.
    #[tokio::test]
    async fn a_relayer_without_a_key_id_is_silenced_when_the_mapping_appears_and_reinstated_by_the_carried_id()
    -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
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

        world.mapping.clear();
        world
            .tick_until_reinstated(Traffic {
                dead_acks: 1,
                ..SET_ASIDE
            })
            .await?;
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
            set_aside: true,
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
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let (dead, dead_id) = (world.dead(), world.dead_id());
        world.run_until_set_aside().await?;
        for _ in 0..16 {
            world.tick(IDLE).await;
        }
        assert_eq!(vec![LapseReason::Blind], world.lapses);
        assert!(!world.step.judge().is_silent(&dead), "no verdict stands");
        assert!(!world.pings.is_empty());

        let answering = Traffic { dead_acks: 1, ..IDLE };
        let (events, first) = world.tick(answering).await;
        assert!(world.step.judge().answered_now(&dead));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AckSilenceEvent::AnsweringAgain { .. }))
        );
        assert!(
            !first.iter().any(|a| matches!(a, SetAsideAction::Reinstate { .. })),
            "the first answer is seen, and is not enough"
        );
        let (_, actions) = world.tick_until_reinstated(answering).await?;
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

    /// A relayer whose link stalls 4 s out of every 5: acknowledgments of what was sent meanwhile arrive in a burst
    /// when the link is back. It gets 7 packets per second, set aside or not (each probe is one more such packet). The
    /// other peer is healthy.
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
            self.waiting += (world.probes_sent - probes_before) as u64;
            result
        }
    }

    /// A relayer that stalls 4 s in 5 is set aside and purged once and stays so: each burst of answers ends a silence,
    /// so it is never out of its silence for the `2 * silence_after` of a witness.
    #[tokio::test]
    async fn a_relayer_that_stalls_four_seconds_in_five_is_set_aside_once_and_stays_set_aside() -> anyhow::Result<()> {
        let mut world = World::new(ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        });
        let pseudonym = HoprPseudonym::random();
        world.fill(pseudonym, 50, 5)?;
        let mut flapping = Flapping::new();
        for _ in 0..280 {
            flapping.tick(&mut world).await;
        }
        assert_eq!(vec![ms(3750)], world.silenced_at, "one purge in 70 s");
        assert!(world.reinstates.is_empty(), "never a witness: {:?}", world.reinstates);
        assert_eq!(1, world.set_asides);
        assert!(world.store.is_relayer_silenced(&world.dead_id()));
        assert_eq!(
            5,
            world.held(&pseudonym),
            "the stock through the other relayer is whole"
        );
        Ok(())
    }

    /// Waiting for corroboration: the store is asked again after 1 s, then 2, 4, 8, 16 and 30 s, and a retry that
    /// is not due asks for nothing. No probe, no reinstatement and no eviction booking meanwhile.
    #[test]
    fn a_peer_not_corroborated_is_asked_again_after_one_second_doubling_to_thirty() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false)
        );
        assert!(policy.uncorroborated(&a, t0), "the first answer of an episode");
        assert!(policy.is_waiting(&a));

        let mut at = t0;
        for wait in [1, 2, 4, 8, 16, 30, 30, 30] {
            let due = at + secs(wait);
            assert!(
                policy.step(due - ms(1), &[], |_| true, |_| false, |_| false).is_empty(),
                "nothing before {wait} s"
            );
            assert_eq!(
                vec![SetAsideAction::Retry(a)],
                policy.step(due, &[], |_| true, |_| false, |_| false),
                "asked again {wait} s after the last answer"
            );
            assert!(!policy.uncorroborated(&a, due), "a retry does not start an episode");
            at = due;
        }
    }

    #[test]
    fn a_waiting_peer_is_not_probed_reinstated_or_expired_before_set_aside_max() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        policy.uncorroborated(&a, t0);
        for k in 1..=500 {
            let now = t0 + secs(k);
            let actions = policy.step(now, &[], |_| true, |_| false, |_| false);
            assert!(
                actions.iter().all(|a| matches!(a, SetAsideAction::Retry(_))),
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
        policy.step(t0, &[silent(a), silent(b)], |_| true, |_| false, |_| false);
        policy.uncorroborated(&a, t0);
        policy.uncorroborated(&b, t0);

        let actions = policy.step(
            t0 + ms(500),
            &[answering(a), lapsed(b, LapseReason::Blind)],
            |_| false,
            |_| false,
            |_| false,
        );
        assert!(actions.is_empty(), "nothing to reinstate, nothing to ask: {actions:?}");
        assert!(!policy.is_set_aside(&a) && !policy.is_set_aside(&b));
        assert_eq!(0, policy.set_aside_count());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(t0 + secs(5), &[silent(a)], |_| true, |_| false, |_| false)
        );
        assert!(policy.uncorroborated(&a, t0 + secs(5)), "a new episode");
    }

    #[test]
    fn the_cooldown_still_defers_a_peer_that_would_wait() {
        let (mut policy, t0, a) = (policy_hold_off(), Instant::now(), peer());
        step(&mut policy, t0, &[silent(a)], true, false);
        step(&mut policy, t0 + ms(2000), &[answering(a)], false, true);
        assert_eq!(
            vec![SetAsideAction::SilentInsideCooldown(a)],
            step(&mut policy, t0 + ms(12_000), &[silent(a)], true, false)
        );
        assert!(!policy.is_set_aside(&a), "deferred, and not waiting either");
        let end = t0 + ms(2000) + COOLDOWN;
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            policy.step(end, &[], |_| true, |_| false, |_| false)
        );
        assert!(policy.uncorroborated(&a, end));
    }

    /// With the hold on, a relayer that answers probes but drops what it relays is held and taken back once; judged
    /// silent again inside the cooldown of the take-back it is purged by its first pass, answers do not reinstate it,
    /// and only the expiry does. A verdict shortly after the expiry is purged at once again, for twice as long.
    #[test]
    fn a_relayer_judged_silent_again_inside_the_cooldown_of_its_take_back_is_given_up_and_stays_out_until_expiry() {
        let max = ReturnRelayerSilenceConfig::default().set_aside_max;
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        assert_eq!(
            vec![SetAsideAction::SetAside(a)],
            step(&mut policy, t0, &[silent(a)], true, false),
            "the first verdict holds"
        );
        assert!(policy.give_up_due(t0).is_empty());
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Answered, ms(5250))],
            without_probes(step(&mut policy, t0 + ms(5250), &[], false, true)),
            "taken back by the witness rule"
        );

        let second = t0 + ms(7500);
        assert!(policy.in_cooldown(&a, second));
        assert_eq!(
            vec![SetAsideAction::SetAsideAtOnce(a)],
            step(&mut policy, second, &[silent(a)], true, false),
            "the second verdict purges by its first pass"
        );
        assert!(policy.is_given_up(&a), "nothing is held, so nothing is given up later");
        assert!(policy.give_up_due(second + max).is_empty());
        assert!(policy.deferred.is_empty(), "nothing is deferred");

        // It answers every probe from now on, and the judge still holds the verdict; the witness rule does not take it
        // back, its end of the cooldown sets nothing aside again, and its answers do not make the probes fast.
        let mut now = second;
        while now + ms(250) < second + max {
            now += ms(250);
            let actions = without_probes(step(&mut policy, now, &[], true, true));
            assert!(
                actions.iter().all(|action| !matches!(
                    action,
                    SetAsideAction::Reinstate { .. } | SetAsideAction::SetAside(_) | SetAsideAction::SetAsideAtOnce(_)
                )),
                "at {now:?}: {actions:?}"
            );
        }
        assert!(policy.deferred.is_empty());
        assert!(policy.set_aside[&a].fast_until.is_none());
        let expired = second + max;
        assert_eq!(
            vec![reinstated(a, ReinstateReason::Expired, max)],
            without_probes(step(&mut policy, expired, &[], false, true)),
            "only the expiry ends it"
        );

        // Shortly after the expiry it is purged at once again, and the lifetime has doubled.
        let third = expired + ms(2000);
        assert_eq!(
            vec![SetAsideAction::SetAsideAtOnce(a)],
            step(&mut policy, third, &[silent(a)], true, false)
        );
        assert!(policy.is_given_up(&a));
        assert_eq!(2 * max, policy.set_aside[&a].lifetime);
    }

    #[test]
    fn a_waiting_peer_is_dropped_after_set_aside_max_and_judged_afresh() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let max = ReturnRelayerSilenceConfig::default().set_aside_max;
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        policy.uncorroborated(&a, t0);
        let mut now = t0;
        while now + secs(30) < t0 + max {
            now += secs(30);
            if !policy.step(now, &[], |_| true, |_| false, |_| false).is_empty() {
                policy.uncorroborated(&a, now);
            }
        }
        assert!(policy.is_waiting(&a));
        assert_eq!(
            vec![SetAsideAction::Dropped(a)],
            policy.step(t0 + max, &[], |_| true, |_| false, |_| false)
        );
        assert!(!policy.is_set_aside(&a));
        assert!(policy.escalation.is_empty(), "no escalation, no reinstatement");
    }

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
        /// When the hold of each peer was given up, per peer index.
        gave_up_at: Vec<(usize, Duration)>,
        /// When each peer was reinstated, per peer index.
        reinstated_at: Vec<(usize, Duration)>,
        /// A link that holds the datagrams to a peer: `(from, to, hold)`: what is sent in `[from, to)` is delivered
        /// (and acknowledged) `hold` later. What is sent before or after is delivered at once.
        stalls: Vec<Option<(Duration, Duration, Duration)>>,
        /// What was sent to each peer, per tick: `(tick, sent, sent total)`, for the peers that have a stall.
        sent_log: Vec<Vec<(Duration, u64, u64)>>,
        /// A link that drops everything for a while: what is sent in `[from, to)` is never acknowledged, so the
        /// totals keep the deficit for good (`acked` trails `sent` by it).
        drops: Vec<Option<(Duration, Duration)>>,
        /// How far each peer's `acked` total trails its `sent` total: what was lost for good, before and during.
        deficit: Vec<u64>,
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
                silenced_ids: SilencedIds::with_hold(!cfg.hold.is_zero()),
                pings: 0,
                silenced_at: Vec::new(),
                uncorroborated: Vec::new(),
                booked: Vec::new(),
                attempts: Vec::new(),
                gave_up_at: Vec::new(),
                reinstated_at: Vec::new(),
                stalls: vec![None; n],
                sent_log: vec![Vec::new(); n],
                drops: vec![None; n],
                deficit: vec![0; n],
            }
        }

        /// Peer `i` has lost `deficit` packets for good before the run starts: its totals start that far apart.
        fn carry_deficit(&mut self, i: usize, deficit: u64) {
            self.peers[i].1 = deficit;
            self.deficit[i] = deficit;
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
                + self.store.held_lens(pseudonym).map_or(0, |(s, p)| s + p)
        }

        /// As [`stock`](Self::stock), into any store, with every other SURB carrying a share.
        fn stock_mixed(
            store: &MemorySurbStore,
            pseudonym: HoprPseudonym,
            through: &[usize],
            first: u8,
        ) -> anyhow::Result<()> {
            store.admit(&pseudonym, 1000);
            let batch = through
                .iter()
                .enumerate()
                .map(|(n, i)| {
                    let surb = if n % 2 == 0 {
                        surb_share(Self::id(*i), n as u32 + 1)?
                    } else {
                        surb_via(Self::id(*i), 2)?
                    };
                    Ok(([first + n as u8; 8], surb))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            store.insert_surbs(pseudonym, batch);
            Ok(())
        }

        /// Ticks of 250 ms up to and including `until`: every peer is sent 10 packets per tick, and acknowledges
        /// them if it is `acking`.
        async fn run(&mut self, until: Duration) {
            while self.elapsed + ms(250) <= until {
                self.elapsed += ms(250);
                for (i, (_, sent, acked)) in self.peers.iter_mut().enumerate() {
                    if self.sending[i] {
                        *sent += 10;
                        if self.drops[i].is_some_and(|(from, to)| self.elapsed >= from && self.elapsed < to) {
                            self.deficit[i] += 10;
                        }
                    }
                    if let Some((from, to, hold)) = self.stalls[i] {
                        let before = self.sent_log[i].last().map_or(0, |(_, _, total)| *total);
                        self.sent_log[i].push((self.elapsed, *sent - before, *sent));
                        if self.acking[i] {
                            let delivered: u64 = self.sent_log[i]
                                .iter()
                                .filter(|(at, ..)| {
                                    let due = if *at >= from && *at < to { *at + hold } else { *at };
                                    due <= self.elapsed
                                })
                                .map(|(_, increment, _)| *increment)
                                .sum();
                            *acked = (*acked).max(delivered);
                        }
                    } else if self.acking[i] {
                        *acked = (*sent).saturating_sub(self.deficit[i]).max(*acked);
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
                        .chain(&applied.gave_up)
                        .chain(applied.uncorroborated.iter().map(|(p, _)| p))
                        .map(|p| (keys[p], self.elapsed)),
                );
                self.silenced_at
                    .extend(applied.silenced.iter().map(|p| (keys[p], self.elapsed)));
                self.gave_up_at
                    .extend(applied.gave_up.iter().map(|p| (keys[p], self.elapsed)));
                self.reinstated_at
                    .extend(actions.iter().filter_map(|action| match action {
                        SetAsideAction::Reinstate { peer, .. } => Some((keys[peer], self.elapsed)),
                        _ => None,
                    }));
                self.uncorroborated
                    .extend(applied.uncorroborated.iter().map(|(p, n)| (keys[p], *n)));
            }
        }
    }

    #[tokio::test]
    async fn the_answering_peers_leave_out_the_peer_set_aside_waiting_ones_and_those_just_recovered()
    -> anyhow::Result<()> {
        // Peer 0 dies; 1 and 2 are healthy; 3 is silent for a while and answers again; 4 is silent for good.
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2], 1)?;
        net.run(ms(500)).await;
        net.acking[3] = false;
        net.acking[4] = false;
        net.run(secs(3)).await;
        assert!(net.step.judge().is_silent(&net.key(3)) && net.step.judge().is_silent(&net.key(4)));
        assert!(net.step.policy().is_some_and(|p| p.is_waiting(&net.key(3))));
        let answering = net.step.answering_peers();
        assert_eq!(
            HashSet::from([net.key(0), net.key(1), net.key(2)]),
            answering,
            "the fresh peers, and not those waiting"
        );

        net.acking[0] = false;
        net.run(secs(6)).await;
        assert_eq!(1, net.silenced_at.len());
        assert_eq!(0, net.silenced_at[0].0);
        assert_eq!(
            HashSet::from([net.key(1), net.key(2)]),
            net.step.answering_peers(),
            "the set-aside peer is left out"
        );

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

    /// Four relayers (peers 0 to 3) share one ring; peer 4 holds none of it and keeps acknowledging. All four stop
    /// answering at once, but traffic to them resumes 0, 1, 2 and 3 s later, so they are judged 1 s apart. Returns
    /// the net at 12 s.
    async fn outage() -> anyhow::Result<(Net, HoprPseudonym)> {
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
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
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
            net.run(ms(500) + secs(i as u64 + 1)).await;
        }
        net.run(secs(12)).await;
        // The last relayer to go silent is never corroborated.
        assert_eq!(Some(0), net.silenced_at.first().map(|(i, _)| *i));
        assert!(net.silenced_at.iter().all(|(i, _)| *i != 3), "{:?}", net.silenced_at);
        assert!(net.step.policy().is_some_and(|p| p.is_waiting(&net.key(3))));
        assert!(!net.store.is_relayer_silenced(&Net::id(3)));
        let (shares, plain) = net.store.tier_lens(&pseudonym).context("ring")?;
        let (held_shares, held_plain) = net.store.held_lens(&pseudonym).context("ring")?;
        assert_eq!(12, shares + plain + held_shares + held_plain, "nothing is gone");
        assert!(held_shares + held_plain >= 1, "relayer 0 is held aside");
        let mut through_last = 0;
        while let Some(found) = net.store.find_surb(SurbMatcher::Pseudonym(pseudonym)) {
            through_last += usize::from(found.surb.first_relayer == Net::id(3));
        }
        assert_eq!(3, through_last, "the stock of the last relayer is kept");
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
        Ok(())
    }

    #[tokio::test]
    async fn one_of_four_dead_while_three_answer_is_set_aside_and_purged_at_the_first_attempt() -> anyhow::Result<()> {
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold: Duration::ZERO,
                ..Default::default()
            },
        );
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

    /// Five peers, two SURBs each through peers 0 to 3. Peers 0 to 3 stop answering at 0.5 s, peer 4 (no stock) at 3 s;
    /// the verdicts lapse (blind node). Peers 0 and 4 answer again at 15 s, 1 to 3 at 18 s: 0 and 4 have just come out
    /// of a silence and vouch for nobody at 17.25 s, so nothing is purged then or later.
    #[tokio::test]
    async fn the_first_peers_to_answer_after_a_blind_outage_get_nobody_purged() -> anyhow::Result<()> {
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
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
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        net.run(ms(500)).await;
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
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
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
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 0, 1], 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.acking[1] = false;
        // Peer 2 goes silent too, and answers again at 20 s: from then on it, and later peer 3, are new witnesses.
        net.acking[2] = false;
        net.acking[3] = false;
        net.run(secs(20)).await;
        assert!(net.silenced_at.is_empty());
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
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold: Duration::ZERO,
                ..Default::default()
            },
        );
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
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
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
        policy.refreshed(&a, t0 + secs(30));
        policy.retry_now(&a, t0 + secs(31));
        assert_eq!(vec![a], policy.refresh_due(t0 + secs(31)));
    }

    #[test]
    fn the_hold_is_given_up_exactly_hold_after_the_confirmation_and_not_with_the_hold_off() {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        assert!(
            policy.give_up_due(t0 + secs(100)).is_empty(),
            "not confirmed: not held yet"
        );
        let confirmed = t0 + secs(2);
        policy.silenced(&a, confirmed);
        assert!(policy.give_up_due(confirmed + cfg.hold - ms(1)).is_empty());
        assert_eq!(vec![a], policy.give_up_due(confirmed + cfg.hold));
        policy.gave_up(&a);
        assert!(policy.is_given_up(&a));
        assert!(policy.give_up_due(confirmed + cfg.hold + secs(60)).is_empty(), "once");

        let mut off = SetAsidePolicy::new(&ReturnRelayerSilenceConfig {
            set_aside: true,
            hold: Duration::ZERO,
            ..cfg
        });
        off.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        off.silenced(&a, t0);
        assert!(
            off.give_up_due(t0 + secs(1000)).is_empty(),
            "with no hold there is nothing to give up"
        );
    }

    #[test]
    fn a_waiting_peer_asked_to_retry_is_asked_at_the_next_step() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        policy.uncorroborated(&a, t0);
        assert!(
            policy
                .step(t0 + ms(250), &[], |_| true, |_| false, |_| false)
                .is_empty()
        );
        policy.retry_now(&a, t0 + ms(250));
        assert_eq!(
            vec![SetAsideAction::Retry(a)],
            policy.step(t0 + ms(250), &[], |_| true, |_| false, |_| false)
        );
    }

    /// No stock at all is no waiting episode worth an info line and a count; stock that is not corroborated is, once,
    /// also when the waiting lapses and starts again within `set_aside_max`.
    #[test]
    fn only_stock_that_is_not_corroborated_is_counted_once_per_episode_across_a_lapse() -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let (mut step, t0, a) = (AckSilenceStep::new(cfg), Instant::now(), peer());
        let wait = |step: &mut AckSilenceStep, at: Instant, stock: usize| -> anyhow::Result<usize> {
            let policy = step.policy.as_mut().context("policy")?;
            policy.step(at, &[silent(a)], |_| true, |_| false, |_| false);
            Ok(step.applied(
                &Applied {
                    uncorroborated: vec![(a, stock)],
                    ..Default::default()
                },
                at,
            ))
        };
        assert_eq!(0, wait(&mut step, t0, 0)?, "no SURB held through it: not counted");
        assert_eq!(1, wait(&mut step, t0 + secs(1), 3)?, "stock appears: counted");
        assert_eq!(0, wait(&mut step, t0 + secs(2), 3)?, "same episode");
        let policy = step.policy.as_mut().context("policy")?;
        policy.step(
            t0 + secs(3),
            &[lapsed(a, LapseReason::Blind)],
            |_| false,
            |_| false,
            |_| false,
        );
        assert!(!policy.is_set_aside(&a));
        assert_eq!(
            0,
            wait(&mut step, t0 + secs(5), 3)?,
            "within set_aside_max of the first: counted once"
        );
        let later = t0 + cfg.set_aside_max + secs(2);
        assert_eq!(1, wait(&mut step, later, 3)?, "a new episode much later counts again");
        Ok(())
    }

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
            let mut step = AckSilenceStep::new(ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            });
            let t0 = Instant::now();
            let policy = step.policy.as_mut().expect("policy");
            policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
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
        assert!(first.contains(&SetAsideAction::Retry(a)), "{first:?}");
        m.attempt(a, 3);

        m.run(3, &[c]);
        let again = m.run(3, &[c, b]);
        assert!(!again.contains(&SetAsideAction::Retry(a)), "{again:?}");

        let d = m.introduce();
        let third = m.run(2, &[c, b, d]);
        assert!(third.contains(&SetAsideAction::Retry(a)), "{third:?}");
    }

    #[test]
    fn a_relayer_without_stock_is_retried_by_the_timer_only() {
        let (mut m, a) = Manual::waiting(0);
        let c = m.introduce();
        m.run(2, &[c]);
        let b = m.introduce();
        let early = m.run(5, &[c, b]);
        assert!(
            !early.contains(&SetAsideAction::Retry(a)),
            "no extra attempt for a relayer with no SURB at all: {early:?}"
        );
        let later = m.run(30, &[c, b]);
        assert!(later.contains(&SetAsideAction::Retry(a)));
    }

    /// An episode that ended because the relayer answered is over: the next one is counted again, however soon.
    #[test]
    fn an_answer_ends_the_episode_for_the_count() -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let (mut step, t0, a) = (AckSilenceStep::new(cfg), Instant::now(), peer());
        let wait = |step: &mut AckSilenceStep, at: Instant| -> anyhow::Result<usize> {
            step.policy
                .as_mut()
                .context("policy")?
                .step(at, &[silent(a)], |_| true, |_| false, |_| false);
            Ok(step.applied(
                &Applied {
                    uncorroborated: vec![(a, 3)],
                    ..Default::default()
                },
                at,
            ))
        };
        assert_eq!(1, wait(&mut step, t0)?);
        step.tick(t0 + secs(30), [(a, 10, 10)]);
        step.tick(t0 + secs(30) + ms(250), [(a, 20, 20)]);
        assert!(step.judge().answered_now(&a));
        assert!(!step.policy().context("policy")?.is_set_aside(&a), "the waiting ended");
        assert_eq!(1, wait(&mut step, t0 + secs(200))?, "a new episode is counted again");
        Ok(())
    }

    /// The per-ring rule: Session A holds SURBs through R0 and a healthy relayer, B through R0 to R3 only, and R0 to R3
    /// all go silent. A purges R0's SURBs and refuses R0; B is not corroborated, keeps every SURB and still pops
    /// R0's.
    #[tokio::test]
    async fn a_ring_nobody_vouches_for_keeps_using_the_silent_relayers_while_another_refuses_one() -> anyhow::Result<()>
    {
        // Hold off: A refuses R0 at the verdict (with the hold on a pop would use R0's held SURBs as a last resort).
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold: Duration::ZERO,
                ..Default::default()
            },
        );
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

    /// The admission seam hands the Session layer the relayers the store marked the pseudonym's ring for, by key id and
    /// with their `since`, and nothing for any other pseudonym (also while the relayer is set aside for it).
    #[test]
    fn the_admission_seam_reports_the_relayers_the_ring_is_marked_for_for_the_right_pseudonym() -> anyhow::Result<()> {
        use hopr_transport_session::SurbAdmissionControl;

        let (relayer, alive) = (HoprKeyIdent::from(7u32), HoprKeyIdent::from(8u32));
        let (hit, other) = (HoprPseudonym::random(), HoprPseudonym::random());
        let admission = crate::StoreSurbAdmission {
            store: MemorySurbStore::default(),
            round_trips: Default::default(),
            sets_relayers_aside: true,
        };
        admission.store.admit(&hit, 100);
        admission.store.admit(&other, 100);
        admission.store.insert_surbs(
            hit,
            vec![([1u8; 8], surb_via(relayer, 2)?), ([2u8; 8], surb_via(alive, 2)?)],
        );
        admission
            .store
            .insert_surbs(other, vec![([3u8; 8], surb_via(relayer, 2)?)]);
        assert!(admission.set_aside_relayers(&hit).is_empty());

        let before = std::time::Instant::now();
        admission
            .store
            .set_aside_relayer(&relayer, &std::iter::once(alive).collect::<HashSet<_>>());
        let told = admission.set_aside_relayers(&hit);
        assert_eq!(1, told.len());
        assert_eq!(7, told[0].key_id);
        assert!(told[0].since >= before);
        assert!(admission.set_aside_relayers(&other).is_empty(), "not marked: not named");

        // A purge happened in the ring (a refuse pass): after the reinstatement the ring keeps naming the relayer, with
        // the same instant, so that the Entry does not read the end of the notices as "the SURBs are back".
        admission.store.unsilence_relayer(&relayer);
        let still = admission.set_aside_relayers(&hit);
        assert_eq!(1, still.len(), "given up and reinstated: still named");
        assert_eq!(told[0].since, still[0].since);
        admission.store.insert_surbs(
            hit,
            vec![([4u8; 8], surb_via(relayer, 2)?), ([5u8; 8], surb_via(alive, 2)?)],
        );
        admission
            .store
            .hold_relayer_aside(&relayer, &std::iter::once(alive).collect::<HashSet<_>>());
        assert_eq!(1, admission.set_aside_relayers(&hit).len());
        admission.store.unsilence_relayer(&relayer);
        assert!(
            admission.set_aside_relayers(&hit).is_empty(),
            "a hold that was taken back is no longer named"
        );
        assert!(
            admission.sets_relayers_aside(),
            "and the policy is what the node was configured with"
        );
        Ok(())
    }

    /// A relayer silent for 5 s that then answers again: the Exit holds its SURBs and takes them back; nothing is
    /// purged or booked, and the stock and pop order are those of a store that never saw the stall.
    #[tokio::test]
    async fn a_relayer_silent_for_five_seconds_and_then_answering_costs_nothing_and_changes_no_order()
    -> anyhow::Result<()> {
        let mut net = Net::new(
            4,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let reference = MemorySurbStore::default();
        let (p, q) = (HoprPseudonym::random(), HoprPseudonym::random());
        let through: Vec<usize> = (0..60).map(|n| n % 3).collect();
        for pseudonym in [p, q] {
            Net::stock_mixed(&net.store, pseudonym, &through, 1)?;
            Net::stock_mixed(&reference, pseudonym, &through, 1)?;
        }
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(5)).await;
        assert_eq!(
            1,
            net.silenced_at.len(),
            "the relayer was held aside, once for both Sessions"
        );
        assert_eq!(
            Some(20),
            net.store.held_lens(&p).map(|(s, p)| s + p),
            "20 SURBs held (shares and plain)"
        );
        net.acking[0] = true;
        net.run(secs(20)).await;

        assert!(net.booked.is_empty(), "nothing was booked: {:?}", net.booked);
        assert!(net.gave_up_at.is_empty());
        assert_eq!(0, net.store.silenced_relayer_count());
        for pseudonym in [p, q] {
            assert_eq!(Some((0, 0)), net.store.held_lens(&pseudonym), "everything is back");
            assert_eq!(60, net.held(&pseudonym));
            assert_eq!(0, net.store.take_discarded_surbs(&pseudonym).total());
            assert_eq!(
                pop_ids(&reference, pseudonym),
                pop_ids(&net.store, pseudonym),
                "the same order"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_relayer_that_does_not_answer_within_the_hold_is_given_up_and_booked_once() -> anyhow::Result<()> {
        let hold = ReturnRelayerSilenceConfig::default().hold;
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        Net::stock_mixed(&net.store, pseudonym, &(0..30).map(|n| n % 3).collect::<Vec<_>>(), 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(8)).await;
        let confirmed = net
            .silenced_at
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .context("held")?;
        assert_eq!(
            10,
            net.store.held_lens(&pseudonym).map(|(s, p)| s + p).unwrap_or(0),
            "10 SURBs held"
        );
        assert!(net.booked.is_empty() && net.gave_up_at.is_empty());
        assert_eq!(30, net.held(&pseudonym), "the level the Entry sees is whole");

        net.run(confirmed + hold - ms(250)).await;
        assert!(net.booked.is_empty(), "nothing booked until the hold is over");
        net.run(confirmed + hold).await;
        assert_eq!(
            vec![(0, confirmed + hold)],
            net.gave_up_at,
            "given up exactly `hold` after the confirmation"
        );
        assert_eq!(vec![(pseudonym, 10)], net.booked, "booked once, for what it held");
        assert_eq!(20, net.held(&pseudonym));
        assert_eq!(Some((0, 0)), net.store.held_lens(&pseudonym));
        net.run(confirmed + hold + secs(30)).await;
        assert_eq!(
            vec![(pseudonym, 10)],
            net.booked,
            "and not again by the refreshes that follow"
        );
        net.stock(pseudonym, &[0], 100)?;
        assert_eq!(
            0,
            pop_ids(&net.store, pseudonym).iter().filter(|id| **id == 100).count()
        );
        Ok(())
    }

    /// With `hold = 0` the verdict purges at once: nothing is held, and there is no give-up.
    #[tokio::test]
    async fn with_the_hold_off_the_first_pass_purges_at_once() -> anyhow::Result<()> {
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold: Duration::ZERO,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        Net::stock_mixed(&net.store, pseudonym, &(0..30).map(|n| n % 3).collect::<Vec<_>>(), 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(30)).await;
        assert_eq!(vec![(pseudonym, 10)], net.booked);
        assert_eq!(Some((0, 0)), net.store.held_lens(&pseudonym));
        assert_eq!(20, net.held(&pseudonym));
        assert!(net.gave_up_at.is_empty(), "no hold, no give-up");
        Ok(())
    }

    /// The passes inside the hold hold, the ones after the give-up refuse: a ring that becomes corroborated during the
    /// hold is held (not purged), and one that appears after the give-up is purged by the next pass directly.
    #[tokio::test]
    async fn refreshes_hold_inside_the_hold_and_refuse_after_the_give_up() -> anyhow::Result<()> {
        let hold = Duration::from_secs(15);
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold,
                ..Default::default()
            },
        );
        let (a, b, c) = (
            HoprPseudonym::random(),
            HoprPseudonym::random(),
            HoprPseudonym::random(),
        );
        net.stock(a, &[0, 1, 0, 1], 1)?;
        net.stock(b, &[0, 0], 10)?; // no witness yet
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(6)).await;
        let confirmed = net.silenced_at[0].1;
        assert_eq!(Some((0, 2)), net.store.held_lens(&a));
        assert_eq!(
            Some((0, 0)),
            net.store.held_lens(&b),
            "B is not corroborated: untouched"
        );

        net.stock(b, &[1], 20)?;
        net.run(confirmed + secs(12)).await;
        assert_eq!(Some((0, 2)), net.store.held_lens(&b), "held, inside the hold");
        assert!(net.booked.is_empty());

        net.run(confirmed + hold + ms(500)).await;
        assert_eq!(Some((0, 0)), net.store.held_lens(&a));
        assert_eq!(Some((0, 0)), net.store.held_lens(&b));
        let mut booked = net.booked.clone();
        booked.sort_by_key(|(_, n)| *n);
        assert_eq!(2, booked.len());
        assert!(booked.contains(&(a, 2)) && booked.contains(&(b, 2)), "{booked:?}");

        net.stock(c, &[0, 0, 1], 40)?;
        net.run(net.elapsed + secs(11)).await;
        assert_eq!(Some((0, 0)), net.store.held_lens(&c), "not held: refused");
        assert_eq!(1, net.held(&c));
        assert!(net.booked.contains(&(c, 2)));
        Ok(())
    }

    #[tokio::test]
    async fn a_ring_that_nobody_vouches_for_at_the_give_up_stays_held_and_is_given_up_when_it_is_vouched_for()
    -> anyhow::Result<()> {
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let a = HoprPseudonym::random();
        net.stock(a, &[0, 1, 0, 1], 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(6)).await;
        assert_eq!(Some((0, 2)), net.store.held_lens(&a));
        let confirmed = net.silenced_at[0].1;
        net.acking[1] = false;
        net.run(confirmed + secs(14)).await;
        assert_eq!(vec![(0, confirmed + secs(10))], net.gave_up_at);
        assert_eq!(
            Some((0, 2)),
            net.store.held_lens(&a),
            "nobody vouched for it: still held"
        );
        assert!(net.booked.is_empty());
        net.acking[1] = true;
        net.run(net.elapsed + secs(20)).await;
        assert_eq!(Some((0, 0)), net.store.held_lens(&a));
        assert_eq!(
            vec![(a, 2)],
            net.booked,
            "given up when it became corroborated, booked once"
        );
        Ok(())
    }

    /// A stalling link: every datagram sent in a 4 s window is held 3 s. Neither the relayer's first answer nor the
    /// late ones that follow take it back; it is taken back at the first tick it is a witness, before the hold is
    /// over. Nothing is purged or booked.
    #[tokio::test]
    async fn a_relayer_whose_link_holds_every_datagram_is_taken_back_at_its_first_answer_plus_two_silence_afters()
    -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let mut net = Net::new(4, cfg);
        let reference = MemorySurbStore::default();
        let (p, q) = (HoprPseudonym::random(), HoprPseudonym::random());
        let through: Vec<usize> = (0..60).map(|n| n % 3).collect();
        for pseudonym in [p, q] {
            Net::stock_mixed(&net.store, pseudonym, &through, 1)?;
            Net::stock_mixed(&reference, pseudonym, &through, 1)?;
        }
        net.stalls[0] = Some((ms(500), ms(4500), secs(3)));
        net.run(secs(30)).await;

        let confirmed = net
            .silenced_at
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .context("held")?;
        let first_answer = ms(500) + secs(3);
        let last_late_answer = ms(4500) + secs(3);
        assert!(
            confirmed < first_answer + secs(1),
            "judged silent about when the first late answer comes"
        );
        let (_, back) = *net.reinstated_at.first().context("taken back")?;
        assert_eq!(1, net.reinstated_at.len());
        assert!(
            back >= first_answer + secs(4) && back <= first_answer + secs(4) + ms(500) && back < confirmed + cfg.hold,
            "taken back {back:?}: at the first answer ({first_answer:?}) plus 2 * silence_after, not at the first or \
             at the late answers that follow it (until {last_late_answer:?}); before the give-up ({:?})",
            confirmed + cfg.hold
        );
        assert!(net.gave_up_at.is_empty());
        assert!(net.booked.is_empty(), "nothing booked: {:?}", net.booked);
        for pseudonym in [p, q] {
            assert_eq!(Some((0, 0)), net.store.held_lens(&pseudonym));
            assert_eq!(60, net.held(&pseudonym));
            assert_eq!(
                pop_ids(&reference, pseudonym),
                pop_ids(&net.store, pseudonym),
                "the same order"
            );
        }
        Ok(())
    }

    /// The limit of the rule: a relayer whose every datagram is held 3 s answers late all the time, with no gap. It is
    /// taken back by the witness rule while its answers are still late: the rule does not measure an answer's age.
    #[tokio::test]
    async fn a_relayer_answering_three_seconds_late_all_the_time_is_taken_back_while_its_answers_are_still_late()
    -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let mut net = Net::new(3, cfg);
        let pseudonym = HoprPseudonym::random();
        Net::stock_mixed(&net.store, pseudonym, &(0..30).map(|n| n % 3).collect::<Vec<_>>(), 1)?;
        net.stalls[0] = Some((ms(500), secs(100), secs(3)));
        net.run(secs(40)).await;
        let confirmed = net
            .silenced_at
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .context("held")?;
        let first_answer = ms(500) + secs(3);
        let (_, back) = *net.reinstated_at.first().context("taken back")?;
        assert!(
            back >= first_answer + secs(4) && back <= first_answer + secs(4) + ms(500) && back < confirmed + cfg.hold,
            "taken back at {back:?}, the first answer ({first_answer:?}) plus 2 * silence_after, while still late"
        );
        assert!(net.gave_up_at.is_empty());
        assert!(net.booked.is_empty());
        Ok(())
    }

    /// After a give-up the relayer is reinstated when it is a witness again, not at its first answer, and the ring
    /// keeps naming it to the end of its window.
    #[tokio::test]
    async fn after_a_give_up_the_relayer_is_taken_back_when_it_is_a_witness_and_the_ring_names_it() -> anyhow::Result<()>
    {
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        Net::stock_mixed(&net.store, pseudonym, &(0..30).map(|n| n % 3).collect::<Vec<_>>(), 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(20)).await;
        assert_eq!(1, net.gave_up_at.len());
        assert!(net.reinstated_at.is_empty());
        net.acking[0] = true;
        net.run(secs(40)).await;
        let (_, back) = *net.reinstated_at.first().context("reinstated")?;
        assert!(
            back >= secs(20) + secs(4),
            "not at the first answer (20.25 s): {back:?}"
        );
        assert!(back <= secs(20) + secs(5), "and when it is a witness: {back:?}");
        assert_eq!(
            1,
            net.store.set_aside_relayers(&pseudonym).len(),
            "the ring still names the relayer it purged"
        );
        assert_eq!(0, net.store.silenced_relayer_count());
        Ok(())
    }

    /// With `hold = 0` the verdict purges, and the relayer is reinstated by the same witness rule.
    #[tokio::test]
    async fn with_the_hold_off_the_verdict_purges_and_the_relayer_is_reinstated_when_it_is_a_witness()
    -> anyhow::Result<()> {
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                hold: Duration::ZERO,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        Net::stock_mixed(&net.store, pseudonym, &(0..30).map(|n| n % 3).collect::<Vec<_>>(), 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(8)).await;
        assert_eq!(vec![(pseudonym, 10)], net.booked, "purged at the verdict");
        net.acking[0] = true;
        net.run(secs(30)).await;
        let (_, back) = *net.reinstated_at.first().context("reinstated")?;
        assert!(back >= secs(8) + secs(4) - ms(250), "not at the first answer: {back:?}");
        assert_eq!(vec![(pseudonym, 10)], net.booked, "and nothing else was booked");
        Ok(())
    }

    #[test]
    fn the_probes_go_every_second_while_the_peer_is_held_and_after_an_answer_and_back_off_otherwise() {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        let probes = |policy: &mut SetAsidePolicy, from: Instant, secs_: u64, witness: bool| -> Vec<u64> {
            let mut at = Vec::new();
            for tick in 0..secs_ * 4 {
                let now = from + ms(250 * tick);
                let actions = policy.step(now, &[], |_| true, |_| false, |_| witness);
                for action in actions {
                    if let SetAsideAction::Probe(peer) = action {
                        at.push((now - t0).as_millis() as u64);
                        policy.probe_sent(&peer, now);
                    }
                }
            }
            at
        };
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        policy.silenced(&a, t0);
        // Held: a probe a second for the whole hold.
        assert_eq!(
            (1..10).map(|n| n * 1000).collect::<Vec<_>>(),
            probes(&mut policy, t0, 10, false)[..9],
            "every second while held"
        );
        // The hold is over: the back-off doubles from where it was (the fast probes did not move it).
        policy.gave_up(&a);
        let after = probes(&mut policy, t0 + secs(10), 30, false);
        let gaps: Vec<_> = after.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(vec![4000, 8000, 16_000], gaps[..3], "doubling: {after:?}");
        let t1 = t0 + secs(100);
        policy.step(t1, &[], |_| true, |_| true, |_| false);
        let fast = probes(&mut policy, t1, 6, false);
        let quiet = cfg.silence_after * 2 + secs(1);
        assert!(
            fast.windows(2).take_while(|w| w[1] - w[0] <= 1000).count() as u64 >= quiet.as_secs() - 1,
            "{fast:?}"
        );
        let later = probes(&mut policy, t1 + secs(6), 30, false);
        let gaps: Vec<_> = later.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            gaps.iter().all(|g| *g >= 8000),
            "back to the back-off, not to fast probes: {later:?}"
        );
    }

    #[test]
    fn a_confirmed_peer_is_reinstated_at_the_first_tick_it_is_a_witness_not_at_its_answer() {
        let (mut policy, t0, a) = (policy(), Instant::now(), peer());
        policy.step(t0, &[silent(a)], |_| true, |_| false, |_| false);
        policy.silenced(&a, t0);
        let actions = policy.step(t0 + secs(3), &[answering(a)], |_| false, |_| true, |_| false);
        assert!(actions.iter().all(|a| !matches!(a, SetAsideAction::Reinstate { .. })));
        assert!(policy.is_set_aside(&a));
        let actions = policy.step(t0 + secs(7), &[], |_| false, |_| false, |_| true);
        assert_eq!(
            1,
            actions
                .iter()
                .filter(|a| matches!(a, SetAsideAction::Reinstate { .. }))
                .count()
        );
        assert!(!policy.is_set_aside(&a));
    }

    /// The two-Session test with the hold on (the default): A holds R0's SURBs, which a pop would use only as a last
    /// resort until the give-up, and refuses R0 after it; B is not corroborated and is untouched either way.
    #[tokio::test]
    async fn with_the_hold_on_a_ring_nobody_vouches_for_is_untouched_and_the_other_gives_up_the_relayer()
    -> anyhow::Result<()> {
        let hold = ReturnRelayerSilenceConfig::default().hold;
        let build = || -> anyhow::Result<(Net, HoprPseudonym, HoprPseudonym)> {
            let net = Net::new(
                5,
                ReturnRelayerSilenceConfig {
                    set_aside: true,
                    ..Default::default()
                },
            );
            let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
            net.stock(a, &[0, 4, 0, 4], 1)?;
            net.stock(b, &[0, 1, 2, 3, 0, 1, 2, 3], 10)?;
            Ok((net, a, b))
        };
        let popped = |net: &Net, pseudonym| {
            std::iter::from_fn(|| net.store.find_surb(SurbMatcher::Pseudonym(pseudonym)))
                .map(|found| found.surb.first_relayer)
                .collect::<Vec<_>>()
        };

        // Before the give-up: A pops its healthy relayer's SURBs first, R0's held ones only when nothing else is left.
        let (mut net, a, b) = build()?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
        }
        net.run(secs(8)).await;
        assert!(net.gave_up_at.is_empty());
        assert_eq!(Some((0, 2)), net.store.held_lens(&a));
        assert_eq!(vec![Net::id(4), Net::id(4), Net::id(0), Net::id(0)], popped(&net, a));
        assert_eq!(8, popped(&net, b).len(), "B is untouched: every SURB");

        let (mut net, a, b) = build()?;
        net.run(ms(500)).await;
        for i in 0..4 {
            net.acking[i] = false;
        }
        let confirmed_by = secs(8);
        net.run(confirmed_by).await;
        let confirmed = net
            .silenced_at
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .context("held")?;
        net.run(confirmed + hold + secs(1)).await;
        assert_eq!(1, net.gave_up_at.iter().filter(|(i, _)| *i == 0).count());
        assert!(
            net.booked.contains(&(a, 2)),
            "A's R0 SURBs were booked at the give-up: {:?}",
            net.booked
        );
        net.stock(a, &[0], 30)?;
        assert_eq!(
            vec![Net::id(4), Net::id(4)],
            popped(&net, a),
            "A hands out no SURB through R0"
        );
        assert_eq!(8, popped(&net, b).len(), "B is unchanged");
        assert!(!net.booked.iter().any(|(p, _)| *p == b));
        Ok(())
    }

    /// One of four relayers dead with the hold on: held at the verdict (the ring keeps all 8), purged and booked at the
    /// give-up: what the hold changes is when the purge is booked, not that it is.
    #[tokio::test]
    async fn with_the_hold_on_one_of_four_dead_is_held_at_the_first_attempt_and_purged_at_the_give_up()
    -> anyhow::Result<()> {
        let hold = ReturnRelayerSilenceConfig::default().hold;
        let mut net = Net::new(
            5,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let pseudonym = HoprPseudonym::random();
        net.stock(pseudonym, &[0, 1, 2, 3, 0, 1, 2, 3], 1)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(6)).await;
        assert_eq!(1, net.silenced_at.len(), "{:?}", net.silenced_at);
        assert!(net.uncorroborated.is_empty(), "never waited");
        assert_eq!(8, net.held(&pseudonym), "held, not purged");
        assert!(net.booked.is_empty());
        let confirmed = net.silenced_at[0].1;
        net.run(confirmed + hold + secs(1)).await;
        assert_eq!(vec![(pseudonym, 2)], net.booked, "booked once, at the give-up");
        assert_eq!(6, net.held(&pseudonym));
        Ok(())
    }

    #[tokio::test]
    async fn with_the_hold_on_a_ring_that_becomes_corroborated_is_purged_and_booked_by_the_give_up()
    -> anyhow::Result<()> {
        let hold = ReturnRelayerSilenceConfig::default().hold;
        let mut net = Net::new(
            3,
            ReturnRelayerSilenceConfig {
                set_aside: true,
                ..Default::default()
            },
        );
        let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
        net.stock(a, &[0, 1, 0, 1], 1)?;
        net.stock(b, &[0, 0, 0], 10)?;
        net.run(ms(500)).await;
        net.acking[0] = false;
        net.run(secs(6)).await;
        assert_eq!(vec![0], net.silenced_at.iter().map(|(i, _)| *i).collect::<Vec<_>>());
        assert_eq!(4, net.held(&a), "held: all four are still in the ring");
        assert_eq!(
            3,
            net.held(&b),
            "B is not corroborated: it keeps and uses the relayer's SURBs"
        );
        assert!(net.booked.is_empty());
        net.stock(b, &[1], 20)?;
        let confirmed = net.silenced_at[0].1;
        net.run(confirmed + hold + secs(11)).await;
        let mut booked = net.booked.clone();
        booked.sort_by_key(|(_, n)| *n);
        assert_eq!(vec![(a, 2), (b, 3)], booked, "both booked once, when the hold ended");
        assert_eq!(2, net.held(&a));
        assert_eq!(1, net.held(&b));
        Ok(())
    }

    /// A relayer whose link drops everything for 3 s under load: what is sent meanwhile is never acknowledged (the
    /// totals keep the deficit), and it answers promptly again after. It is held, then taken back at the first tick
    /// it is a witness, before the give-up; nothing is purged or booked, and the stock and pop order are the
    /// reference store's. `deficit` is the unacknowledged packets the peer carries from before the silence.
    async fn a_link_that_drops_everything_for_a_while(deficit: u64) -> anyhow::Result<()> {
        let cfg = ReturnRelayerSilenceConfig {
            set_aside: true,
            ..Default::default()
        };
        let mut net = Net::new(4, cfg);
        net.carry_deficit(0, deficit);
        let reference = MemorySurbStore::default();
        let (p, q) = (HoprPseudonym::random(), HoprPseudonym::random());
        let through: Vec<usize> = (0..60).map(|n| n % 3).collect();
        for pseudonym in [p, q] {
            Net::stock_mixed(&net.store, pseudonym, &through, 1)?;
            Net::stock_mixed(&reference, pseudonym, &through, 1)?;
        }
        net.drops[0] = Some((ms(1000), ms(4000)));
        net.run(secs(30)).await;

        let confirmed = net
            .silenced_at
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, at)| *at)
            .context("held")?;
        let first_answer = ms(4000);
        let (_, back) = *net.reinstated_at.first().context("taken back")?;
        assert_eq!(1, net.reinstated_at.len());
        assert!(
            back >= first_answer + secs(4) && back <= first_answer + secs(4) + ms(500),
            "taken back at the first tick it is a witness ({:?}), not later: {back:?}",
            first_answer + secs(4)
        );
        assert!(
            back < confirmed + cfg.hold,
            "before the give-up ({:?})",
            confirmed + cfg.hold
        );
        assert!(net.gave_up_at.is_empty());
        assert!(net.booked.is_empty(), "nothing booked: {:?}", net.booked);
        for pseudonym in [p, q] {
            assert_eq!(Some((0, 0)), net.store.held_lens(&pseudonym));
            assert_eq!(60, net.held(&pseudonym));
            assert_eq!(
                pop_ids(&reference, pseudonym),
                pop_ids(&net.store, pseudonym),
                "the same order"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_relayer_whose_link_drops_everything_for_three_seconds_is_taken_back_at_its_first_witness_tick()
    -> anyhow::Result<()> {
        a_link_that_drops_everything_for_a_while(0).await
    }

    #[tokio::test]
    async fn the_same_with_a_few_hundred_unacknowledged_packets_carried_from_long_before() -> anyhow::Result<()> {
        a_link_that_drops_everything_for_a_while(400).await
    }
}
