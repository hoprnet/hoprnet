//! [`ServiceGate`] — bounded predeposit egress gate for PIX sessions.
//!
//! While the current front cycle is unfunded, the gate enforces a provisional packet budget from
//! Exit to Entry. Once that cycle is funded, it admits packets only while those served for the front
//! cycle stay below a monotone credit that the supervisor derives from the shares the Entry has
//! returned (bounded by the cycle's quota, plus the pipeline slack for packets carrying none of them). A paid handoff
//! restores the allowance for an unfunded successor. On poisoning, all acquires fail permanently.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use hopr_protocol_pix::SsaIndex;

use crate::utils::SlotNotify;

/// Error returned when the gate is poisoned.
#[derive(Debug, Clone, thiserror::Error)]
#[error("service gate is poisoned (session closed)")]
pub struct GateClosed;

/// Why the gate refused a packet.
///
/// A closed enum, so it can be a metric label — the same argument as
/// `SessionPixCloseReason`, and it is carried for the same reason:
/// an operator asked "why is egress stalled" needs to tell an Entry that has not deposited from one
/// that has deposited but stopped returning shares. Those are different faults with different
/// remedies, and a bare "refused" conflates them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub enum GateBlockReason {
    /// Unfunded, and the current front has spent its whole predeposit allowance. Service resumes
    /// when the deposit confirms, or when a paid handoff restores the allowance for a successor.
    PredepositExhausted,
    /// Funded, but the front cycle has been served up to its credit: the shares that came back plus
    /// the pipeline slack. Service resumes when a progress notification for that cycle raises it.
    ShareLag,
}

/// What the gate answered a packet with.
///
/// Replaces the `bool` this used to be. Both refusal sites already knew which case they were —
/// carrying it costs nothing, allocates nothing, and is what lets the egress path report *why* it
/// parked rather than only that it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    /// A permit was taken; the packet may go.
    Admitted,
    /// No permit is available right now, for this reason.
    Blocked(GateBlockReason),
}

/// Bounded predeposit service gate for a single PIX session.
///
/// # Parking
///
/// While the front is unfunded, exhausting its predeposit budget parks [`acquire`](Self::acquire).
/// Once funded, exhausting the front cycle's credit parks on the same mechanism. On
/// [`release_service`](Self::release_service), [`withhold_service`](Self::withhold_service),
/// [`credit_progress`](Self::credit_progress), or [`poison`](Self::poison), all parked callers are
/// woken.
pub struct ServiceGate {
    /// Monotonic number of packets served.
    served: AtomicU64,
    /// Of those, the ones taken from a predeposit allowance rather than from funded service.
    ///
    /// Monotonic over the life of the gate and never reset by a rotation, so it is a share of
    /// [`served`](Self::served) rather than a per-front figure — see
    /// [`served_split`](Self::served_split), which is the only reader.
    served_predeposit: AtomicU64,
    /// Predeposit budget restored after each paid front-cycle handoff.
    predeposit_budget: u64,
    /// Remaining predeposit budget (tracked separately so we can park on 0).
    remaining: AtomicU64,
    /// Whether the current front cycle is funded.
    funded: AtomicBool,
    /// Whether any front of this gate has ever been funded.
    ///
    /// Monotone, unlike [`funded`](Self::funded), which a [`withhold_service`](Self::withhold_service)
    /// takes back for an unfunded successor. A Session that has been paid once holds something worth
    /// keeping across a reconnect, whichever front it stands at now.
    ever_funded: AtomicBool,
    /// Incremented after every mode publication.
    ///
    /// Permit acquisition performs an RMW on this epoch before committing its counter update. That
    /// gives mode transitions and permits one atomic ordering point: a permit either belongs to the
    /// old front or observes the new mode, rather than loading `funded` before a transition and
    /// committing after it.
    mode_epoch: AtomicU64,
    /// Whether the Session's data plane is detached, awaiting its client's return.
    ///
    /// Carried on the gate because it is the one object the slot and the supervisor's worker share,
    /// and a level in a shared cell cannot be lost or reordered the way a pair of events on a bounded
    /// channel can. The worker reads it on every turn.
    data_plane_detached: AtomicBool,
    /// Whether the gate is poisoned.
    poisoned: AtomicBool,
    /// Waker for parked writers.
    notify: SlotNotify,
    /// Pipeline slack: the credit a front starts with, before any of its shares have come back.
    slack: u64,
    /// Cap on the credit earned by one cycle's shares: the shares the Entry may emit for it. The
    /// slack comes on top, so service per cycle is bounded by `quota + slack`.
    quota: u64,
    /// The cycle the accounting below belongs to (`SsaIndex`), starting with a Session's first. `0` after a
    /// paid handoff with no successor yet: the next cycle to be funded takes that window over.
    front: AtomicU32,
    /// Value of `served` when the front's accounting window started.
    base: AtomicU64,
    /// Packets of the window that could not bring back a share of the front: those served before it was
    /// funded, and those that spend what its predecessor left in the SURB store. They count towards the
    /// quota but not towards the slack. Written only by the gate transitions.
    unproven: AtomicU64,
    /// Packets that may be served for the front since `base`; raised monotonically within a front.
    credit: AtomicU64,
}

impl ServiceGate {
    /// Create a new gate with the given predeposit budget and pipeline slack, and no credit cap.
    #[cfg(any(test, feature = "benchmark"))]
    pub fn new(predeposit_budget: u64, slack: u64) -> Arc<Self> {
        Self::with_quota(predeposit_budget, slack, u64::MAX)
    }

    /// Create a new gate whose per-cycle service is bounded by `quota + slack`.
    pub fn with_quota(predeposit_budget: u64, slack: u64, quota: u64) -> Arc<Self> {
        Arc::new(Self {
            served: AtomicU64::new(0),
            served_predeposit: AtomicU64::new(0),
            predeposit_budget,
            remaining: AtomicU64::new(predeposit_budget),
            funded: AtomicBool::new(false),
            ever_funded: AtomicBool::new(false),
            mode_epoch: AtomicU64::new(0),
            data_plane_detached: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            notify: SlotNotify::new(),
            slack,
            quota,
            front: AtomicU32::new(SsaIndex::MIN.get()),
            base: AtomicU64::new(0),
            unproven: AtomicU64::new(0),
            credit: AtomicU64::new(slack),
        })
    }

    /// Whether the front cycle may be served one more packet, given the `served` count just read.
    #[inline]
    fn within_credit(&self, served: u64) -> bool {
        served.saturating_sub(self.base.load(Ordering::Acquire)) < self.credit.load(Ordering::Acquire)
    }

    /// Start a new accounting window for `front` counting from the `served` snapshot `base`.
    ///
    /// The credit is lowered before the base moves, so a reader that sees only one of the two stores
    /// refuses rather than over-admits; the caller publishes the epoch after.
    fn start_window(&self, front: u32, base: u64) {
        self.credit.store(self.slack, Ordering::Release);
        self.base.store(base, Ordering::Release);
        self.unproven.store(0, Ordering::Release);
        self.front.store(front, Ordering::Release);
    }

    /// What an unfunded front has not yet spent of the packets carried over to it, given the `served` count
    /// just read. Those SURBs stay queued when the front fails, so the next one inherits them.
    fn unspent_carry(&self, served: u64) -> u64 {
        if self.funded.load(Ordering::Acquire) {
            return 0;
        }
        let spent = served.saturating_sub(self.base.load(Ordering::Acquire));
        self.unproven.load(Ordering::Acquire).saturating_sub(spent)
    }

    /// Raise the credit to what `earned` packets of returned shares allow, returning whether it rose.
    fn raise_credit(&self, earned: u64) -> bool {
        let credit = earned
            .saturating_add(self.unproven.load(Ordering::Acquire))
            .min(self.quota)
            .saturating_add(self.slack);
        self.credit.fetch_max(credit, Ordering::AcqRel) < credit
    }

    /// Whether `front` is the funded front and has been served all it can ever be charged for,
    /// `quota + slack`.
    ///
    /// No share raises its credit any further, so only a handoff to another cycle resumes service.
    pub fn quota_spent(&self, front: SsaIndex) -> bool {
        self.funded.load(Ordering::Acquire)
            && self.front.load(Ordering::Acquire) == front.get()
            && self
                .served
                .load(Ordering::Acquire)
                .saturating_sub(self.base.load(Ordering::Acquire))
                >= self.quota.saturating_add(self.slack)
    }

    /// Acquire a service permit.
    ///
    /// After funding, admits packets while those served for the front cycle stay below its credit
    /// (see [`credit_progress`](Self::credit_progress)). Parks on `SlotNotify` when the credit or the
    /// predeposit budget is exhausted.
    pub async fn acquire(self: &Arc<Self>) -> Result<(), GateClosed> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(GateClosed);
        }

        loop {
            if self.poisoned.load(Ordering::Acquire) {
                return Err(GateClosed);
            }

            let mode_epoch = self.mode_epoch.load(Ordering::Acquire);
            if self.funded.load(Ordering::Acquire) {
                // Funded path: credit-checking CAS loop.
                let served = self.served.load(Ordering::Acquire);
                if !self.within_credit(served) {
                    // Credit exhausted — park.
                    let notified = self.notify.notified();

                    // Double-check after registering interest.
                    if self.poisoned.load(Ordering::Acquire) {
                        return Err(GateClosed);
                    }
                    if self.mode_epoch.load(Ordering::Acquire) != mode_epoch || !self.funded.load(Ordering::Acquire) {
                        continue;
                    }
                    if self.within_credit(self.served.load(Ordering::Acquire)) {
                        // Credit was raised while registering — retry.
                        continue;
                    }

                    notified.await;
                    continue;
                }

                // Re-check poison right before CAS so that a concurrent
                // poison() is not missed between the entry check and here.
                if self.poisoned.load(Ordering::Acquire) {
                    return Err(GateClosed);
                }

                if !self.mode_is_current(mode_epoch) {
                    continue;
                }

                if self
                    .served
                    .compare_exchange(served, served + 1, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Ok(());
                }
                // CAS failed — retry.
                continue;
            }

            // Not yet funded — try predeposit budget.
            let remaining = self.remaining.load(Ordering::Acquire);

            if remaining > 0 {
                // Re-check poison right before CAS so that a concurrent
                // poison() is not missed between the entry check and here.
                if self.poisoned.load(Ordering::Acquire) {
                    return Err(GateClosed);
                }
                if !self.mode_is_current(mode_epoch) {
                    continue;
                }
                if self
                    .remaining
                    .compare_exchange(remaining, remaining - 1, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    // Counted here as well as on the synchronous path: a writer that parked on an
                    // exhausted allowance and was woken by a paid handoff takes its permit through
                    // *this* branch, and a split that missed those would attribute predeposit
                    // service to the funded bucket.
                    //
                    // Published before `served`, and `served` published with `Release`, so that
                    // `served_split`'s acquire load of `served` cannot see this permit in the total
                    // while still reading the old predeposit count — see its documentation.
                    self.served_predeposit.fetch_add(1, Ordering::Relaxed);
                    self.served.fetch_add(1, Ordering::Release);
                    return Ok(());
                }
                // CAS failed — retry.
                continue;
            }

            // Budget exhausted — park.
            //
            // Register interest FIRST, then re-check conditions. This
            // prevents a missed wake-up: without the double-check, a
            // concurrent release_service()/poison() can call
            // notify_waiters() between the budget check above and the
            // Notified creation below, and the new Notified would never
            // observe that notification.
            let notified = self.notify.notified();

            // Double-check: after registering, re-read all conditions
            // that could have changed since the last load above.
            if self.poisoned.load(Ordering::Acquire) {
                return Err(GateClosed);
            }
            if self.mode_epoch.load(Ordering::Acquire) != mode_epoch || self.funded.load(Ordering::Acquire) {
                // Re-enter the loop — the funded path handles credit checks.
                continue;
            }
            if self.remaining.load(Ordering::Acquire) > 0 {
                continue;
            }

            // Budget exhausted — park and wait for wake-up.
            notified.await;
        }
    }

    /// Current value of the served counter.
    pub fn served_total(&self) -> u64 {
        self.served.load(Ordering::Acquire)
    }

    /// Packets served against the current front's predeposit allowance and not yet paid for.
    ///
    /// Zero while funded, and that is the definition rather than an approximation: funding is
    /// exactly the event that converts the allowance the current front spent into service the Entry
    /// has paid for, so there is nothing outstanding to report. A later
    /// [`withhold_service`](Self::withhold_service) restores the whole allowance for an unfunded
    /// successor, and the figure starts climbing again from zero for that cycle.
    ///
    /// Read once per supervisor turn rather than per packet, so the two relaxed loads are not on any
    /// hot path.
    pub fn predeposit_exposure(&self) -> u64 {
        if self.funded.load(Ordering::Acquire) {
            return 0;
        }
        self.predeposit_budget
            .saturating_sub(self.remaining.load(Ordering::Acquire))
    }

    /// Packets served for a funded front beyond what its shares and unproven packets have earned.
    ///
    /// That is `served - base - (credit - slack)`, so it is at most the slack and zero while unfunded
    /// (where [`predeposit_exposure`](Self::predeposit_exposure) applies). Read once per supervisor
    /// turn, never per packet.
    pub fn share_debt(&self) -> u64 {
        if !self.funded.load(Ordering::Acquire) {
            return 0;
        }
        let served = self.served.load(Ordering::Acquire);
        let base = self.base.load(Ordering::Acquire);
        let credit = self.credit.load(Ordering::Acquire);
        if credit == u64::MAX {
            // Saturated by an enormous slack: the gate cannot block, and what was earned is no longer known.
            return 0;
        }
        let earned = credit.saturating_sub(self.slack);
        // Capped, since a read across a window change can pair the old base with the new credit.
        served.saturating_sub(base).saturating_sub(earned).min(self.slack)
    }

    /// Whether any front of this gate has ever been funded. Monotone; see the field.
    pub fn ever_funded(&self) -> bool {
        self.ever_funded.load(Ordering::Acquire)
    }

    /// Marks the Session's data plane detached (`true`) or attached (`false`).
    pub fn set_data_plane_detached(&self, detached: bool) {
        self.data_plane_detached.store(detached, Ordering::Release);
    }

    /// Whether the Session's data plane is detached.
    pub fn data_plane_detached(&self) -> bool {
        self.data_plane_detached.load(Ordering::Acquire)
    }

    /// Whether the gate has been poisoned, which is permanent.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn funded(&self) -> bool {
        self.funded.load(Ordering::Acquire)
    }

    /// Linearization point shared by a permit and mode publication.
    fn mode_is_current(&self, epoch: u64) -> bool {
        self.mode_epoch
            .compare_exchange(epoch, epoch, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Publish funded mode for `front` and wake all parked writers.
    ///
    /// Funding the front the gate already accounts for keeps its base, so packets served for it in
    /// predeposit stay charged to its quota, but as [`unproven`](Self::unproven) they leave it the
    /// slack. Any other front starts a fresh window, so it never pays for the cycle before it.
    ///
    /// `earned` is what the shares already accepted for `front` allow (see
    /// [`credit_progress`](Self::credit_progress)). `carried` is how many SURBs its predecessor left
    /// ahead of it; packets on them count as unproven too, up to the predeposit budget. They also count towards
    /// the quota, so they shrink the room left for `front`'s own packets.
    pub fn release_service(self: &Arc<Self>, front: SsaIndex, earned: u64, carried: u64) {
        let served = self.served.load(Ordering::Acquire);
        let funded = self.funded.load(Ordering::Acquire);
        match self.front.load(Ordering::Acquire) {
            // `0`: the window started before its cycle was known.
            current if current == front.get() || (current == 0 && !funded) => {
                if !funded {
                    // Predeposit packets spend what the predecessor left queued first.
                    let predeposit = served.saturating_sub(self.base.load(Ordering::Acquire));
                    self.unproven.fetch_max(predeposit, Ordering::AcqRel);
                }
                self.front.store(front.get(), Ordering::Release);
            }
            _ => {
                let carried = carried.saturating_add(self.unspent_carry(served));
                self.start_window(front.get(), served);
                self.unproven
                    .store(carried.min(self.predeposit_budget), Ordering::Release);
            }
        }
        self.raise_credit(earned);
        // Published after the window, so a caller that observes `funded` and the new epoch observes
        // the window too.
        self.funded.store(true, Ordering::Release);
        self.ever_funded.store(true, Ordering::Release);
        self.mode_epoch.fetch_add(1, Ordering::Release);
        // Wake all parkers — predeposit-parked writers re-enter and take the funded path.
        self.notify.notify_waiters();
    }

    /// Return to predeposit mode for the next unfunded front cycle, `front`, with `carried` as in
    /// [`release_service`](Self::release_service), for when it is funded.
    ///
    /// `restore_allowance` grants the whole predeposit budget again. Without it, `front` gets what its
    /// predecessor left of it.
    ///
    /// The window base is snapshotted before predeposit mode opens, so every successor packet counts,
    /// and the window is published after the epoch, so an acquirer that sees it also sees the new
    /// epoch. An old-window permit landing after the snapshot is charged to the successor (strict).
    /// Parked credit waiters are woken to re-evaluate the predeposit branch.
    pub fn withhold_service(self: &Arc<Self>, front: Option<SsaIndex>, carried: u64, restore_allowance: bool) {
        let base = self.served.load(Ordering::Acquire);
        let carried = carried.saturating_add(self.unspent_carry(base));
        if restore_allowance {
            self.remaining.store(self.predeposit_budget, Ordering::Release);
        }
        self.funded.store(false, Ordering::Release);
        self.mode_epoch.fetch_add(1, Ordering::Release);
        // After the epoch: an acquirer that sees the new window also sees the new epoch, so its
        // `mode_is_current` fails and it retries into the predeposit path.
        self.start_window(front.map_or(0, SsaIndex::get), base);
        self.unproven
            .store(carried.min(self.predeposit_budget), Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Raise the credit of `front` to `min(quota, earned + unproven) + slack` and wake writers parked on
    /// it, where `earned` is the absolute number of packets its returned shares allow.
    ///
    /// A call for any other cycle, and one that does not raise the credit, change nothing.
    pub fn credit_progress(self: &Arc<Self>, front: SsaIndex, earned: u64) {
        if self.front.load(Ordering::Acquire) == front.get() && self.raise_credit(earned) {
            self.notify.notify_waiters();
        }
    }

    /// Poison the gate: prevent all further acquires.
    ///
    /// Parked and future callers receive [`GateClosed`].
    ///
    /// # Semantics
    ///
    /// After `poison()` returns, at most one in-flight `acquire()` per
    /// concurrent caller may still observe the gate as not poisoned (a
    /// parked awaiter that wakes before the poison store is visible).
    pub fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Non-blocking try-acquire — the egress fast path.
    ///
    /// Returns [`GateVerdict::Admitted`] on success, [`GateVerdict::Blocked`] with the reason if the
    /// predeposit budget is exhausted (and the gate not yet funded) or the front's credit is spent (gate
    /// funded), or [`GateClosed`] if poisoned.
    ///
    /// `Blocked` means *the gate refused*, and only ever that: both branches retry a lost
    /// compare-exchange rather than reporting it. Contention on `served` is not a refusal — service
    /// was available and the caller would be turned away anyway — and with several concurrent egress
    /// writers, reporting it as one converts contention into spurious refusals on the documented
    /// fast path.
    ///
    /// Every outgoing data packet of a supervised Session comes through here, and service is
    /// available for all but a vanishing fraction of them, so this answering synchronously is what
    /// keeps gating off the allocator: only [`acquire`](Self::acquire)'s parking path needs a future
    /// large enough to box, and that path is about to block anyway. The same argument is why the
    /// funded branch below does not count anything of its own: it is the steady state, at the
    /// Session's full packet rate, and the split it would produce is available by subtraction.
    pub fn try_acquire_sync(&self) -> Result<GateVerdict, GateClosed> {
        loop {
            if self.poisoned.load(Ordering::Acquire) {
                return Err(GateClosed);
            }

            let mode_epoch = self.mode_epoch.load(Ordering::Acquire);
            if self.funded.load(Ordering::Acquire) {
                let served = self.served.load(Ordering::Acquire);
                if !self.within_credit(served) {
                    if !self.mode_is_current(mode_epoch) {
                        continue;
                    }
                    return Ok(GateVerdict::Blocked(GateBlockReason::ShareLag));
                }
                if self.poisoned.load(Ordering::Acquire) {
                    return Err(GateClosed);
                }
                if !self.mode_is_current(mode_epoch) {
                    continue;
                }
                if self
                    .served
                    .compare_exchange(served, served + 1, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Ok(GateVerdict::Admitted);
                }
                continue;
            }

            // Try to consume from the current front's predeposit budget.
            let remaining = self.remaining.load(Ordering::Acquire);
            if remaining == 0 {
                if !self.mode_is_current(mode_epoch) {
                    continue;
                }
                return Ok(GateVerdict::Blocked(GateBlockReason::PredepositExhausted));
            }
            if self.poisoned.load(Ordering::Acquire) {
                return Err(GateClosed);
            }
            if !self.mode_is_current(mode_epoch) {
                continue;
            }
            if self
                .remaining
                .compare_exchange(remaining, remaining - 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                // Predeposit first, then `served` with `Release`: the publication order
                // `served_split` relies on, documented there.
                self.served_predeposit.fetch_add(1, Ordering::Relaxed);
                self.served.fetch_add(1, Ordering::Release);
                return Ok(GateVerdict::Admitted);
            }
        }
    }

    /// Packets this gate has admitted, split into `(predeposit, funded)`.
    ///
    /// Counted on the predeposit branch only, and derived for the funded one. That asymmetry is the
    /// whole point: at deployed dimensions the funded branch carries essentially all of a Session's
    /// egress — tens of thousands of packets a second across a node — while the predeposit branch
    /// carries at most `max_predeposit_packets` per front rotation. A second `fetch_add` on the
    /// steady-state path would be paid on every packet to produce a number that subtraction already
    /// gives exactly.
    ///
    /// # The publication order, and why it is that way round
    ///
    /// The two loads are not atomic with respect to each other, so a concurrent predeposit permit
    /// can land between them and be seen by one load but not the other. Which of the two tears is
    /// possible decides whether that permit is merely *late* or is actually *miscounted*, and the
    /// writers pick which by the order they publish in.
    ///
    /// A predeposit permit therefore increments `served_predeposit` first and publishes `served`
    /// with [`Release`](Ordering::Release). The acquire load of `served` below synchronizes with
    /// that store, so seeing the permit in the total guarantees seeing it in the predeposit count
    /// too: the derived funded figure can never come out one *high*, which would report a
    /// predeposit packet as funded and then report it again as predeposit on the next read.
    ///
    /// The surviving tear is the harmless one — `served_predeposit` new against `served` old, which
    /// makes the derived funded figure one *low*. Nothing is lost and the next read is consistent
    /// again, but a consumer keeping a watermark must not store the regressed value or it will
    /// re-cross that ground: see
    /// [`PixSessionTelemetry::flush_egress`](super::telemetry::PixSessionTelemetry), which clamps.
    pub fn served_split(&self) -> (u64, u64) {
        let served = self.served.load(Ordering::Acquire);
        let predeposit = self.served_predeposit.load(Ordering::Acquire);
        (predeposit, served.saturating_sub(predeposit))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Context;

    use super::*;

    fn idx(n: u32) -> SsaIndex {
        SsaIndex::new(n).expect("test indices are non-zero")
    }

    /// Helper: create a gate with a generous ceiling for tests that don't
    /// care about the ceiling behavior.
    fn gate_with_ceiling(predeposit: u64) -> Arc<ServiceGate> {
        ServiceGate::new(predeposit, u64::MAX)
    }

    fn admitted_until_blocked(gate: &ServiceGate) -> anyhow::Result<u64> {
        let mut admitted = 0;
        while gate.try_acquire_sync()? == GateVerdict::Admitted {
            admitted += 1;
        }
        Ok(admitted)
    }

    /// `new` stores what it is given and starts both flags clear.
    ///
    /// Named after that and nothing more. The `min(target_useful_shares - 1, max_predeposit_packets)`
    /// this used to claim to test is computed in `spawn_supervisor_worker`, not here — this file
    /// cannot observe it — and is covered there by `zero_predeposit_config_reaches_the_gate_as_strict_prepay`
    /// and `predeposit_budget_is_bounded_by_the_ssa_dimensions`.
    #[tokio::test]
    async fn new_stores_its_budget_and_slack_and_starts_unfunded() {
        let gate = ServiceGate::new(100, 256);
        assert_eq!(gate.remaining.load(Ordering::Acquire), 100);
        assert_eq!(gate.slack, 256);
        assert_eq!(gate.credit.load(Ordering::Acquire), 256);
        assert!(!gate.funded.load(Ordering::Acquire));
        assert!(!gate.poisoned.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn acquire_succeeds_within_budget() {
        let gate = gate_with_ceiling(3);
        for _ in 0..3 {
            gate.acquire().await.unwrap();
        }
        assert_eq!(gate.served_total(), 3);
    }

    #[tokio::test]
    async fn acquire_parks_when_predeposit_budget_exhausted() {
        let gate = gate_with_ceiling(1);
        gate.acquire().await.unwrap();

        let gate_clone = gate.clone();
        let parked =
            tokio::spawn(async move { tokio::time::timeout(Duration::from_millis(200), gate_clone.acquire()).await });

        let result = parked.await.unwrap();
        assert!(result.is_err(), "expected timeout");
    }

    #[tokio::test]
    async fn release_service_wakes_parked_writers() {
        let gate = gate_with_ceiling(0); // No predeposit budget.
        let gate_clone = gate.clone();

        let parked = tokio::spawn(async move {
            gate_clone.acquire().await.unwrap();
            42u32
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.release_service(idx(1), 0, 0);

        let result = parked.await.unwrap();
        assert_eq!(result, 42);
        assert!(gate.funded.load(Ordering::Acquire));
    }

    /// Strict prepay: a gate with no predeposit budget serves nothing until it is funded.
    ///
    /// Several tests above already happen to use a zero budget to reach some other behaviour, but
    /// none of them states this configuration's contract, which is the whole of what an Exit
    /// choosing `max_predeposit_packets = 0` is buying. A change that admitted even one packet
    /// before funding would pass every one of those and fail only here.
    #[tokio::test]
    async fn a_zero_budget_gate_serves_nothing_until_funded() {
        let gate = ServiceGate::new(0, 10);

        // Nothing, on either path.
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync().expect("a fresh gate is not poisoned"),
            "the synchronous path must refuse while unfunded with no budget"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), gate.acquire())
                .await
                .is_err(),
            "the async path must park rather than admit"
        );
        assert_eq!(gate.served_total(), 0, "a refused packet must not be counted as served");

        // A writer parked before funding is woken by it, not left pending.
        let parked = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.acquire().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.release_service(idx(1), 0, 0);
        parked
            .await
            .unwrap()
            .expect("funding must wake the writer parked on an empty budget");

        // Service is then ordinary, and the ceiling counts from funding rather than from a
        // predeposit allowance that was never spent.
        assert_eq!(
            GateVerdict::Admitted,
            gate.try_acquire_sync().expect("a funded gate is not poisoned")
        );
        assert_eq!(gate.served_total(), 2);
    }

    #[tokio::test]
    async fn funded_gate_surrenders_at_ceiling() {
        let gate = ServiceGate::new(0, 10); // Ceiling of 10.
        gate.release_service(idx(1), 0, 0);

        // Serve up to the ceiling.
        for _ in 0..10 {
            gate.acquire().await.unwrap();
        }

        // 11th should park (ceiling exceeded).
        let gate_clone = gate.clone();
        let parked =
            tokio::spawn(async move { tokio::time::timeout(Duration::from_millis(100), gate_clone.acquire()).await });
        let result = parked.await.unwrap();
        assert!(result.is_err(), "expected timeout due to ceiling");

        assert_eq!(gate.served_total(), 10);
    }

    #[tokio::test]
    async fn credit_progress_reopens_exactly_the_credit_it_adds() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 10);
        gate.release_service(idx(1), 0, 0);
        for _ in 0..10 {
            gate.acquire().await.context("slack must be served")?;
        }
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );

        // Four earned packets buy four more packets, not a fresh window of ten.
        gate.credit_progress(idx(1), 4);
        for _ in 0..4 {
            gate.acquire().await.context("credited packets must be served")?;
        }
        assert_eq!(gate.served_total(), 14);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn credit_progress_wakes_credit_parked_writer() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 5);
        gate.release_service(idx(1), 0, 0);

        for _ in 0..5 {
            gate.acquire().await?;
        }

        let parked = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.acquire().await })
        };

        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.credit_progress(idx(1), 1);

        tokio::time::timeout(Duration::from_secs(1), parked)
            .await
            .context("the raised credit must wake the writer")???;
        assert_eq!(gate.served_total(), 6);
        Ok(())
    }

    /// A lower, equal or other-cycle credit mints nothing, and `quota + slack` caps the rest.
    #[tokio::test]
    async fn stale_foreign_and_over_quota_credits_mint_nothing() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(0, 4, 4);
        gate.release_service(idx(1), 0, 0);
        gate.credit_progress(idx(1), 2);

        gate.credit_progress(idx(1), 1); // stale
        gate.credit_progress(idx(1), 2); // duplicate
        gate.credit_progress(idx(2), 100); // another cycle
        let mut admitted = 0;
        while gate.try_acquire_sync()? == GateVerdict::Admitted {
            admitted += 1;
        }
        assert_eq!(6, admitted);

        gate.credit_progress(idx(1), u64::MAX);
        while gate.try_acquire_sync()? == GateVerdict::Admitted {
            admitted += 1;
        }
        assert_eq!(8, admitted, "credit must never exceed quota + slack");
        Ok(())
    }

    /// Packets carrying none of the cycle's shares use the slack up front; the shares' credit then
    /// raises the bound to `quota + slack` and no further.
    #[tokio::test]
    async fn slack_is_admitted_without_credit_and_credit_stops_at_quota_plus_slack() -> anyhow::Result<()> {
        let (quota, slack) = (32_u64, 64_u64);
        let gate = ServiceGate::with_quota(0, slack, quota);
        gate.release_service(idx(1), 0, 0);
        let mut admitted = 0;
        while gate.try_acquire_sync()? == GateVerdict::Admitted {
            admitted += 1;
        }
        assert_eq!(slack, admitted, "share-less packets are covered by the slack alone");

        gate.credit_progress(idx(1), quota);
        while gate.try_acquire_sync()? == GateVerdict::Admitted {
            admitted += 1;
        }
        assert_eq!(slack + quota, admitted);

        gate.credit_progress(idx(1), u64::MAX);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );
        Ok(())
    }

    /// One accepted share buys at most `ceil(emitted / threshold)` packets, however often it is repeated.
    #[tokio::test]
    async fn one_accepted_share_buys_at_most_its_scaled_packets() -> anyhow::Result<()> {
        // threshold 3, emitted 4: a share is worth 4/3 packets, so one share buys ceil(4/3) = 2.
        let (slack, per_share_num, per_share_den) = (2_u64, 4_u64, 3_u64);
        let gate = ServiceGate::new(0, slack);
        gate.release_service(idx(1), 0, 0);
        while gate.try_acquire_sync()? == GateVerdict::Admitted {}

        let earned_by = |shares: u64| shares * per_share_num / per_share_den;
        for _ in 0..3 {
            gate.credit_progress(idx(1), earned_by(1));
        }
        let before = gate.served_total();
        while gate.try_acquire_sync()? == GateVerdict::Admitted {}
        assert!(gate.served_total() - before <= per_share_num.div_ceil(per_share_den));
        Ok(())
    }

    /// Packets served for a cycle in predeposit count towards its quota once its deposit lands, but leave it
    /// the slack: none of them may have brought back a share that could pay them off.
    #[tokio::test]
    async fn predeposit_packets_count_towards_the_quota_but_not_the_slack() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(30, 10, 35);
        assert_eq!(30, admitted_until_blocked(&gate)?);

        gate.release_service(idx(1), 0, 0);
        assert_eq!(10, admitted_until_blocked(&gate)?, "the slack is untouched");

        gate.credit_progress(idx(1), u64::MAX);
        assert_eq!(
            5,
            admitted_until_blocked(&gate)?,
            "the 30 predeposit packets leave 5 of a quota of 35"
        );
        assert!(gate.quota_spent(idx(1)));
        Ok(())
    }

    /// Shares accepted before the deposit landed are credited as it lands.
    #[tokio::test]
    async fn funding_credits_what_the_front_already_earned() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(0, 10, 100);
        gate.release_service(idx(1), 7, 0);
        assert_eq!(17, admitted_until_blocked(&gate)?);
        assert!(!gate.quota_spent(idx(1)), "parked on its credit, with quota left");
        Ok(())
    }

    /// A funded cycle that takes over from an unfunded one does not pay for what that one was served.
    #[tokio::test]
    async fn a_funded_front_is_not_charged_for_an_unfunded_predecessor() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(50, 10, 100);
        gate.withhold_service(Some(idx(1)), 0, true);
        assert_eq!(50, admitted_until_blocked(&gate)?);

        gate.release_service(idx(2), 0, 0);
        assert_eq!(
            10,
            admitted_until_blocked(&gate)?,
            "the slack only, on a window of its own"
        );
        gate.credit_progress(idx(2), 100);
        assert_eq!(100, admitted_until_blocked(&gate)?, "and its whole quota is left");
        Ok(())
    }

    /// A window opened before its cycle was known belongs to the first cycle funded on it.
    #[tokio::test]
    async fn the_first_funded_cycle_adopts_a_window_without_a_front() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(5, 10, 100);
        gate.release_service(idx(1), 0, 0);
        gate.withhold_service(None, 0, true);
        assert_eq!(5, admitted_until_blocked(&gate)?);

        gate.release_service(idx(2), 100, 0);
        assert_eq!(
            105,
            admitted_until_blocked(&gate)?,
            "quota + slack, less the 5 served before"
        );
        Ok(())
    }

    /// The carried SURBs outlive an unfunded successor that fails, less those it already spent.
    #[rstest::rstest]
    #[case::next_unfunded(false)]
    #[case::next_funded(true)]
    fn unspent_carry_passes_on_when_an_unfunded_successor_fails(#[case] funded: bool) -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(20, 4, 100);
        gate.release_service(idx(1), 0, 0);
        gate.withhold_service(Some(idx(2)), 9, true);
        for _ in 0..2 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        }
        if !funded {
            gate.withhold_service(Some(idx(3)), 0, false);
        }
        gate.release_service(idx(3), 0, 0);
        assert_eq!(7 + 4, admitted_until_blocked(&gate)?);
        Ok(())
    }

    /// What a predecessor left queued outlives the wait for the successor's deposit, less what the wait spent.
    #[tokio::test]
    async fn carried_packets_survive_until_the_successor_is_funded() -> anyhow::Result<()> {
        for (served_unfunded, expected) in [(0_u64, 8 + 10), (3, 5 + 10), (12, 10)] {
            let gate = ServiceGate::with_quota(20, 10, 100);
            gate.release_service(idx(1), 0, 0);
            gate.withhold_service(Some(idx(2)), 8, true);
            for _ in 0..served_unfunded {
                assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
            }
            gate.release_service(idx(2), 0, 0);
            assert_eq!(
                expected,
                admitted_until_blocked(&gate)?,
                "{served_unfunded} served unfunded"
            );
        }
        Ok(())
    }

    /// An unfunded cycle that takes over from another gets no new allowance, but a window of its own.
    #[tokio::test]
    async fn an_unfunded_successor_of_an_unfunded_front_keeps_the_rest_of_its_allowance() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(30, 10, 100);
        for _ in 0..12 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        }
        gate.withhold_service(Some(idx(2)), 0, false);
        assert_eq!(18, admitted_until_blocked(&gate)?);

        gate.release_service(idx(2), 100, 0);
        assert_eq!(
            100 + 10 - 18,
            admitted_until_blocked(&gate)?,
            "only its own 18 predeposit packets are charged to its quota"
        );
        Ok(())
    }

    /// What a predecessor left queued is allowed for up to the predeposit budget, within the quota.
    #[tokio::test]
    async fn carried_packets_are_bounded_by_the_predeposit_budget_and_the_quota() -> anyhow::Result<()> {
        for (budget, quota, carried, expected) in [(20, 100, 5, 15), (20, 100, 1_000, 30), (20, 12, 1_000, 22)] {
            let gate = ServiceGate::with_quota(budget, 10, quota);
            gate.release_service(idx(1), 0, 0);
            gate.release_service(idx(2), 0, carried);
            assert_eq!(
                expected,
                admitted_until_blocked(&gate)?,
                "budget {budget}, quota {quota}, carried {carried}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn poison_errors_parked_and_future_acquires() {
        let gate = gate_with_ceiling(0); // No predeposit budget → will park.
        let gate_clone = gate.clone();

        let parked = tokio::spawn(async move { gate_clone.acquire().await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.poison();

        let result = parked.await.unwrap();
        assert!(result.is_err());

        // Future acquires also fail.
        let gate_clone = gate.clone();
        let result = gate_clone.acquire().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn served_total_is_monotonic_under_concurrency() {
        let gate = gate_with_ceiling(1000);
        let mut handles = Vec::new();

        for _ in 0..10 {
            let g = gate.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..100 {
                    g.acquire().await.unwrap();
                }
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(gate.served_total(), 1000);
    }

    #[tokio::test]
    async fn try_acquire_sync_succeeds_within_budget() {
        let gate = gate_with_ceiling(5);
        for _ in 0..5 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
        }
        assert_eq!(gate.served_total(), 5);
    }

    #[tokio::test]
    async fn try_acquire_sync_reports_predeposit_exhaustion_when_the_budget_is_spent() {
        let gate = gate_with_ceiling(2);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync().unwrap()
        );
        assert_eq!(gate.served_total(), 2);
    }

    #[tokio::test]
    async fn try_acquire_sync_succeeds_after_funding() {
        let gate = gate_with_ceiling(0);

        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync().unwrap()
        );
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
        assert_eq!(gate.served_total(), 1);
    }

    #[tokio::test]
    async fn try_acquire_sync_honors_credit_after_funding() {
        let gate = ServiceGate::new(0, 5);
        gate.release_service(idx(1), 0, 0);

        for _ in 0..5 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
        }
        // 6th should hit the ceiling.
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync().unwrap()
        );

        gate.credit_progress(idx(1), 1);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync().unwrap());
    }

    #[tokio::test]
    async fn try_acquire_sync_errors_when_poisoned() {
        let gate = gate_with_ceiling(10);
        gate.poison();
        assert!(gate.try_acquire_sync().is_err());
    }

    /// Funding the front the gate already accounts for keeps its base: nothing served is forgotten.
    #[tokio::test]
    async fn funding_the_same_front_keeps_its_base() -> anyhow::Result<()> {
        let gate = ServiceGate::new(50, 5);
        gate.withhold_service(Some(idx(1)), 0, true);
        for _ in 0..10 {
            gate.acquire().await.context("predeposit allowance")?;
        }
        let base = gate.base.load(Ordering::Acquire);

        gate.release_service(idx(1), 0, 0);
        assert_eq!(gate.base.load(Ordering::Acquire), base);
        assert_eq!(gate.credit.load(Ordering::Acquire), 10 + 5);
        Ok(())
    }

    /// Withholding under strict prepay refuses service even when the old window was exhausted and
    /// the new window's slack would admit. A true interleaving is not deterministic, so this checks
    /// the end state.
    #[tokio::test]
    async fn withhold_with_exhausted_window_refuses_under_strict_prepay() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 2);
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );

        gate.withhold_service(Some(idx(2)), 0, true);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn withholding_restores_the_predeposit_budget_for_the_next_paid_handoff() -> anyhow::Result<()> {
        let gate = ServiceGate::new(2, 10);

        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);

        gate.withhold_service(None, 0, true);
        assert!(!gate.funded());
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn strict_prepay_is_restored_when_service_is_withheld() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 10);
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);

        gate.withhold_service(None, 0, true);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync()?
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.acquire())
                .await
                .is_err(),
            "the async path must park after a strict-prepay rotation too"
        );
        Ok(())
    }

    #[tokio::test]
    async fn withholding_wakes_a_ceiling_parked_writer_into_the_new_allowance() -> anyhow::Result<()> {
        let gate = ServiceGate::new(1, 1);
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);

        let mut parked = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.acquire().await })
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut parked)
                .await
                .is_err(),
            "the writer must first park on the funded ceiling"
        );

        gate.withhold_service(None, 0, true);
        tokio::time::timeout(Duration::from_secs(1), parked).await???;
        assert_eq!(gate.served_total(), 2);
        Ok(())
    }

    /// Exposure tracks the current front's unpaid service, and funding is what clears it.
    ///
    /// Zero once funded is the contract rather than an approximation: funding converts the
    /// allowance the front spent into service the Entry has paid for, so an Exit reading
    /// `hopr_pix_predeposit_exposure_packets` sees only what it is still owed.
    #[tokio::test]
    async fn predeposit_exposure_tracks_the_current_front_and_clears_on_funding() -> anyhow::Result<()> {
        let gate = ServiceGate::new(4, 10);
        assert_eq!(0, gate.predeposit_exposure(), "nothing served, nothing exposed");

        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(2, gate.predeposit_exposure());

        gate.release_service(idx(1), 0, 0);
        assert_eq!(
            0,
            gate.predeposit_exposure(),
            "the deposit paid for what the allowance advanced"
        );

        // Funded service is not exposure however much of it there is.
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(0, gate.predeposit_exposure());

        // A paid handoff restores the whole allowance for an unfunded successor, and the successor's
        // own exposure starts again from nothing rather than inheriting its predecessor's.
        gate.withhold_service(None, 0, true);
        assert_eq!(0, gate.predeposit_exposure());
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(1, gate.predeposit_exposure());
        Ok(())
    }

    /// The served split attributes each packet to whatever paid for it, across a full rotation.
    ///
    /// The funded component is derived rather than counted, so the property worth stating is that
    /// the derivation is exact: the two halves must always sum to `served_total`, whichever branch
    /// admitted the packet and whichever of the two entry points it came through.
    #[tokio::test]
    async fn the_served_split_attributes_every_packet_to_what_paid_for_it() -> anyhow::Result<()> {
        let gate = ServiceGate::new(3, 100);
        assert_eq!((0, 0), gate.served_split());

        // Two on the allowance, synchronously.
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!((2, 0), gate.served_split());

        // One more on the allowance, through the async path — which is the one a writer woken by a
        // handoff takes, and would be attributed to the wrong bucket if only the sync path counted.
        gate.acquire().await?;
        assert_eq!((3, 0), gate.served_split());

        // Funding moves the accounting without rewriting history: the three already served stay
        // charged to the allowance.
        gate.release_service(idx(1), 0, 0);
        for _ in 0..5 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        }
        assert_eq!((3, 5), gate.served_split());

        // A paid handoff restores the allowance, and the next packets are unpaid again.
        gate.withhold_service(None, 0, true);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!((4, 5), gate.served_split());

        let (predeposit, funded) = gate.served_split();
        assert_eq!(
            gate.served_total(),
            predeposit + funded,
            "the split must account for every packet the gate admitted"
        );
        Ok(())
    }

    /// A concurrent reader of the split never sees predeposit service as funded.
    ///
    /// The two loads in `served_split` are not atomic with respect to each other, so a permit
    /// landing between them is visible to one and not the other. On a gate that has never been
    /// funded the answer is knowable regardless: every packet came off the allowance, so the derived
    /// funded figure must be zero at *every* observation, however the reads interleave.
    ///
    /// That is the invariant the predeposit path's publication order buys — `served_predeposit`
    /// first, `served` released — and it is worth a test because the failure is silent: a reader
    /// that saw the total move before the split would emit the packet as funded, and the watermark
    /// on the other side cannot take that back.
    ///
    /// Note this cannot fail on x86, whose store ordering makes the wrong order accidentally
    /// correct. It is the weaker targets and the compiler's own freedom to reorder two relaxed
    /// read-modify-writes that this pins down.
    #[tokio::test]
    async fn a_concurrent_split_never_attributes_predeposit_service_to_the_funded_bucket() {
        const PACKETS: u64 = 20_000;

        let gate = ServiceGate::new(PACKETS, u64::MAX);
        // Both sides are released together. Without it the admissions can be over before the
        // sampling loop first looks, which would leave the test passing on nothing.
        let start = Arc::new(std::sync::Barrier::new(2));
        let admitting = {
            let gate = gate.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..PACKETS {
                    assert_eq!(
                        GateVerdict::Admitted,
                        gate.try_acquire_sync().expect("an unpoisoned gate with allowance left")
                    );
                }
            })
        };
        start.wait();

        // Sample first, check for completion second, so the body runs whatever the scheduler does.
        loop {
            let (predeposit, funded) = gate.served_split();
            assert_eq!(
                0, funded,
                "this gate was never funded, so every one of its {predeposit} packets came off the allowance — a \
                 non-zero funded figure is a torn read being counted"
            );
            if admitting.is_finished() {
                break;
            }
        }
        admitting.join().expect("the admitting thread must not panic");

        assert_eq!((PACKETS, 0), gate.served_split(), "and the final split is exact");
    }

    /// A strict-prepay gate has no allowance to expose, whatever happens to it.
    #[tokio::test]
    async fn a_zero_budget_gate_exposes_nothing() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 10);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            gate.try_acquire_sync()?
        );
        assert_eq!(0, gate.predeposit_exposure());

        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(0, gate.predeposit_exposure());
        Ok(())
    }

    /// Share debt is the slack in use: zero unfunded, zero for unproven packets, bounded by the slack.
    #[tokio::test]
    async fn share_debt_is_the_slack_in_use_and_never_exceeds_it() -> anyhow::Result<()> {
        // Unfunded: the predeposit exposure applies, the share debt does not.
        let gate = ServiceGate::with_quota(3, 4, 6);
        gate.try_acquire_sync()?;
        gate.try_acquire_sync()?;
        assert_eq!(0, gate.share_debt());

        // Funded with the two predeposit packets unproven: they are not debt.
        gate.release_service(idx(1), 0, 0);
        assert_eq!(0, gate.share_debt());
        for expected in 1..=4 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
            assert_eq!(expected, gate.share_debt());
        }
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );
        assert_eq!(4, gate.share_debt(), "at the slack, and no further");

        // Earned packets pay the debt down; the cap at the quota keeps it at the slack.
        gate.credit_progress(idx(1), 3);
        assert_eq!(1, gate.share_debt());
        gate.credit_progress(idx(1), 100);
        for _ in 0..4 {
            gate.try_acquire_sync()?;
        }
        assert_eq!(4, gate.share_debt());
        Ok(())
    }

    /// A slack so large that the credit saturates reports no debt, rather than counting unproven packets.
    #[tokio::test]
    async fn a_saturated_credit_reports_no_share_debt() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(3, u64::MAX, 6);
        gate.try_acquire_sync()?;
        gate.try_acquire_sync()?;
        gate.release_service(idx(1), 0, 0);
        assert_eq!(0, gate.share_debt());
        Ok(())
    }

    /// Share debt starts from zero in a new window, and a strict-prepay front has none until it serves.
    #[tokio::test]
    async fn share_debt_restarts_with_each_window() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 3);
        assert_eq!(0, gate.share_debt());
        gate.release_service(idx(1), 0, 0);
        gate.try_acquire_sync()?;
        gate.try_acquire_sync()?;
        assert_eq!(2, gate.share_debt());

        gate.release_service(idx(2), 0, 0);
        assert_eq!(0, gate.share_debt());
        gate.try_acquire_sync()?;
        assert_eq!(1, gate.share_debt());
        Ok(())
    }

    /// A read between `start_window`'s two stores pairs the new credit with the old base; the debt stays at the slack.
    #[tokio::test]
    async fn a_read_inside_a_window_change_reports_at_most_the_slack() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(0, 4, 32);
        gate.release_service(idx(1), 32, 0);
        for _ in 0..30 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        }
        // `start_window` lowers the credit first; the base has not moved yet.
        gate.credit.store(gate.slack, Ordering::Release);
        assert_eq!(4, gate.share_debt());
        Ok(())
    }

    /// Carried packets count towards the quota, so after a handoff the debt reaches the slack once the quota is
    /// spent, though every share of the cycle came back.
    #[tokio::test]
    async fn share_debt_reaches_the_slack_at_the_quota_after_a_handoff_with_carried_packets() -> anyhow::Result<()> {
        let gate = ServiceGate::with_quota(16, 4, 32);
        gate.release_service(idx(1), 0, 0);
        gate.release_service(idx(2), 0, 11);
        for _ in 0..11 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
            assert_eq!(0, gate.share_debt(), "carried packets are unproven, not debt");
        }
        gate.credit_progress(idx(2), 32);
        for _ in 0..21 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        }
        assert_eq!(0, gate.share_debt());
        for expected in 1..=4 {
            assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
            assert_eq!(expected, gate.share_debt());
        }
        assert!(gate.quota_spent(idx(2)), "25 packets of its own and 11 carried");
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );
        Ok(())
    }

    /// Whatever a reader catches while writers serve and the window changes, the debt is never above the slack.
    #[tokio::test]
    async fn a_concurrent_share_debt_never_exceeds_the_slack() -> anyhow::Result<()> {
        const SLACK: u64 = 4;
        const QUOTA: u64 = 1_000;
        let gate = ServiceGate::with_quota(0, SLACK, QUOTA);
        gate.release_service(idx(1), QUOTA, 0);
        let mut writers: Vec<_> = (0..3)
            .map(|_| {
                let gate = gate.clone();
                tokio::task::spawn_blocking(move || {
                    for _ in 0..20_000 {
                        let _ = gate.try_acquire_sync();
                    }
                })
            })
            .collect();
        let switcher = gate.clone();
        writers.push(tokio::task::spawn_blocking(move || {
            for front in 2..2_000 {
                switcher.release_service(idx(front), QUOTA, 0);
                std::thread::yield_now();
            }
        }));
        while !writers.iter().all(|w| w.is_finished()) {
            assert!(gate.share_debt() <= SLACK);
        }
        for writer in writers {
            writer.await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_new_funded_front_gets_a_fresh_credit_window() -> anyhow::Result<()> {
        let gate = ServiceGate::new(0, 2);
        gate.release_service(idx(1), 0, 0);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );

        // A funded-to-funded front handoff stays open but starts a new window at the slack: the
        // predecessor's raised credit does not carry over, and neither does a late notification for it.
        gate.release_service(idx(2), 0, 0);
        gate.credit_progress(idx(1), 100);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(GateVerdict::Admitted, gate.try_acquire_sync()?);
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::ShareLag),
            gate.try_acquire_sync()?
        );
        Ok(())
    }
}
