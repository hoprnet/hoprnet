use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use hopr_api::types::primitive::prelude::{Address, HoprBalance};
use parking_lot::{Mutex, RwLock};

/// Number of most recent ticket indices of the current epoch that [`ReplayWindow`] is guaranteed to remember.
const REPLAY_WINDOW: u64 = 4096;
/// Default per-issuer limit of expired, never-acknowledged expected value before relaying is refused (1 wxHOPR).
pub fn default_max_expired_unacked() -> HoprBalance {
    HoprBalance::new_base(1)
}
/// Words of the ring bitmap: the window plus one spare word, so that the oldest index of the window stays in the ring.
const REPLAY_WORDS: usize = (REPLAY_WINDOW / 64) as usize + 1;
/// Maximum number of expired tickets per issuer whose charge is remembered, so a late acknowledgement, hand-over or
/// release can reverse exactly that ticket's bad debt without unbounded retention.
const MAX_TRACKED_EXPIRED_CHARGES: usize = REPLAY_WINDOW as usize;

/// Sliding window of the ticket indices accepted in the current channel epoch, as a ring bitmap without a timer.
///
/// An index whose word has left the ring is refused, because it can no longer be told apart from a replay.
struct ReplayWindow {
    epoch: u32,
    highest: u64,
    words: [u64; REPLAY_WORDS],
}

impl ReplayWindow {
    fn slot_of(index: u64) -> (usize, u64) {
        ((index / 64 % REPLAY_WORDS as u64) as usize, 1 << (index % 64))
    }

    /// Whether the ticket was not accepted yet and is not too old to be told apart from a replay.
    fn is_fresh(&self, epoch: u32, index: u64) -> bool {
        if epoch != self.epoch {
            return epoch > self.epoch;
        }
        if index > self.highest {
            return true;
        }
        if (self.highest / 64 - index / 64) >= REPLAY_WORDS as u64 {
            return false;
        }
        let (word, bit) = Self::slot_of(index);
        self.words[word] & bit == 0
    }

    /// Marks a [fresh](Self::is_fresh) ticket as accepted; a higher epoch starts a new window.
    fn record(&mut self, epoch: u32, index: u64) {
        if epoch > self.epoch {
            *self = Self::new(epoch, index);
            return;
        }
        if index > self.highest {
            let advanced = index / 64 - self.highest / 64;
            if advanced >= REPLAY_WORDS as u64 {
                self.words = [0; REPLAY_WORDS];
            } else {
                for word in self.highest / 64 + 1..=index / 64 {
                    self.words[(word % REPLAY_WORDS as u64) as usize] = 0;
                }
            }
            self.highest = index;
        }
        let (word, bit) = Self::slot_of(index);
        self.words[word] |= bit;
    }

    fn new(epoch: u32, index: u64) -> Self {
        let mut window = Self {
            epoch,
            highest: index,
            words: [0; REPLAY_WORDS],
        };
        let (word, bit) = Self::slot_of(index);
        window.words[word] |= bit;
        window
    }
}

#[derive(Clone, Copy)]
struct ReservationEntry {
    value: HoprBalance,
    /// Set when the reservation resolved as a winning ticket, so its expiry does not count as bad debt.
    acknowledged: bool,
}

#[derive(Clone, Copy)]
struct ExpiredCharge {
    seq: u64,
    value: HoprBalance,
}

/// Reservations of one issuer: lookup by `(epoch, index)` plus insertion order for lazy expiry.
#[derive(Default)]
struct IssuerReservations {
    entries: HashMap<(u32, u64), ReservationEntry>,
    order: VecDeque<(Instant, (u32, u64))>,
    reserved: HoprBalance,
    /// Expected value of reservations that expired without an acknowledgement or hand-over (bad debt).
    ///
    /// Expiry moves value here instead of returning it to the free stake; the bucket is keyed by issuer and therefore
    /// survives channel epoch changes and close/reopen cycles.
    expired_unacked: HoprBalance,
    /// Charges already in [`Self::expired_unacked`], keyed by ticket, so that a late acknowledgement, hand-over or
    /// release can reverse only that ticket's debt. Bounded to [`MAX_TRACKED_EXPIRED_CHARGES`]; charges evicted from
    /// this map stay counted in the bad-debt bucket.
    expired_charges: HashMap<(u32, u64), ExpiredCharge>,
    /// Expired charges ordered by when they were recorded, so eviction drops the oldest expired charge.
    expired_order: BTreeMap<u64, (u32, u64)>,
    /// Monotonic sequence for [`Self::expired_order`].
    next_expired_seq: u64,
    /// Cumulative face value handed over to the ticket manager; monotonic, as slots are never removed.
    handed_over: HoprBalance,
    /// Indices accepted so far; `None` until the first ticket.
    window: Option<ReplayWindow>,
}

impl IssuerReservations {
    fn prune(&mut self, now: Instant, ttl: Duration) {
        while let Some(&(inserted, key)) = self.order.front() {
            if now.saturating_duration_since(inserted) < ttl {
                break;
            }
            self.order.pop_front();
            // Released or handed-over reservations have no entry anymore. An unacknowledged entry becomes bad
            // debt instead of returning to the available stake; an acknowledged win is dropped (so an undelivered
            // hand-over cannot hold it forever) without creating debt.
            if let Some(entry) = self.entries.remove(&key) {
                self.reserved -= entry.value;
                if !entry.acknowledged {
                    self.expired_unacked += entry.value;
                    self.track_expired_charge(key, entry.value);
                }
            }
        }
    }

    fn track_expired_charge(&mut self, key: (u32, u64), value: HoprBalance) {
        let seq = self.next_expired_seq;
        self.next_expired_seq += 1;
        if let Some(previous) = self.expired_charges.insert(key, ExpiredCharge { seq, value }) {
            self.expired_order.remove(&previous.seq);
        }
        self.expired_order.insert(seq, key);
        while self.expired_charges.len() > MAX_TRACKED_EXPIRED_CHARGES {
            let Some((_, oldest)) = self.expired_order.pop_first() else {
                break;
            };
            self.expired_charges.remove(&oldest);
        }
    }

    /// Reverses the bad debt of one expired ticket once it is settled late; returns the reversed value.
    fn settle_expired(&mut self, key: (u32, u64)) -> Option<HoprBalance> {
        let charge = self.expired_charges.remove(&key)?;
        self.expired_order.remove(&charge.seq);
        self.expired_unacked -= charge.value;
        Some(charge.value)
    }
}

/// Why [`UnackedValueLedger::try_reserve`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveError {
    /// The ticket index was already used, is too old to be told apart from a used one, or belongs to a past epoch.
    IndexUsed,
    /// The face value does not fit; carries the net available stake (`stake - reserved - expired_unacked`), which
    /// also excludes value handed over to the ticket manager since the handoff mark was read.
    Insufficient(HoprBalance),
    /// The issuer's cumulative expired-unacknowledged value exceeds the configured bad-debt limit.
    BadDebtExceeded {
        /// Expired unacknowledged expected value of the issuer.
        debt: HoprBalance,
        /// Configured per-issuer limit.
        limit: HoprBalance,
    },
}

/// Releases an incoming ticket's reservation on drop unless [disarmed](Self::disarm), so a failed decode or a
/// decoded packet dropped before the ticket processor accepts it leaves nothing reserved.
pub struct IncomingReservationGuard {
    ledger: Arc<UnackedValueLedger>,
    key: (Address, u32, u64),
    armed: bool,
}

impl IncomingReservationGuard {
    /// Creates a guard that releases the reservation of the ticket `(issuer, epoch, index)` on drop unless
    /// [disarmed](Self::disarm).
    pub fn new(ledger: Arc<UnackedValueLedger>, issuer: Address, epoch: u32, index: u64) -> Self {
        Self {
            ledger,
            key: (issuer, epoch, index),
            armed: true,
        }
    }

    /// Keeps the reservation once the ticket processor has accepted the ticket.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IncomingReservationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.ledger.release(&self.key.0, self.key.1, self.key.2);
        }
    }
}

impl std::fmt::Debug for IncomingReservationGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingReservationGuard")
            .field("armed", &self.armed)
            .finish()
    }
}

/// Tracks the expected value (`amount * win_prob`) of accepted but not yet acknowledged incoming tickets
/// per issuer, so that the funds check of a relay counts them against the channel stake.
///
/// A reservation is released on a losing acknowledgement, handed over on a winning ticket, or expires lazily after
/// the given time-to-live. A winning ticket whose acknowledgement arrived is marked acknowledged, so expiry before
/// hand-over releases it without bad debt. An unacknowledged reservation's expiry does **not** return it to the
/// available stake: it is moved into a per-issuer expired-unacknowledged (bad debt) bucket, which stays counted
/// against the stake across channel epochs and close/reopen cycles. Once that bucket exceeds the configured
/// per-issuer limit, further packets from the issuer are refused before the relay looks up its outgoing channel or
/// signs a ticket.
///
/// The bad-debt bucket is not repaid by unrelated traffic and does not decay, so an honest issuer whose packets
/// repeatedly go unacknowledged (for example because the next hop is offline, the relay's own transport fails, or a
/// malicious next hop withholds acknowledgements) accumulates debt until the limit is reached, after which that relay
/// refuses the issuer until a restart. A ticket that is settled after its reservation expired (a late acknowledgement,
/// hand-over or release) reverses only its own charge. Debt can therefore be attributed to an honest issuer by a
/// malicious or slow next hop that withholds acknowledgements. The default 1 wxHOPR limit is intended to
/// leave a margin at production economics, but the ticket price comes from an on-chain oracle and is not bounded by
/// this crate: if the minimum price times the path position exceeds the limit, a single expired ticket refuses the
/// issuer until a restart. Operators should size the limit accordingly.
///
/// It also refuses ticket indices that were already used, with a per-issuer window of the last 4096 indices of the
/// current epoch (about 0.5 KiB per issuer). The window and the bad-debt bucket are kept in memory only and do not
/// outlive a restart.
pub struct UnackedValueLedger {
    ttl: Duration,
    /// Per-issuer cumulative expected value of expired, never-acknowledged tickets allowed before relaying stops.
    max_expired_unacked: HoprBalance,
    /// One slot per issuer; bounded by the number of signature-verified incoming channel issuers.
    issuers: RwLock<HashMap<Address, Arc<Mutex<IssuerReservations>>>>,
}

impl UnackedValueLedger {
    /// Creates a ledger whose reservations expire after `ttl` and whose default bad-debt limit per issuer is
    /// `default_max_expired_unacked` (1 wxHOPR).
    pub fn new(ttl: Duration) -> Self {
        Self::new_with_bad_debt_limit(ttl, default_max_expired_unacked())
    }

    /// Creates a ledger whose reservations expire after `ttl` and which refuses an issuer once its cumulative
    /// expired-unacknowledged expected value exceeds `max_expired_unacked`.
    pub fn new_with_bad_debt_limit(ttl: Duration, max_expired_unacked: HoprBalance) -> Self {
        Self {
            ttl,
            max_expired_unacked,
            issuers: RwLock::default(),
        }
    }

    fn slot(&self, issuer: &Address) -> Arc<Mutex<IssuerReservations>> {
        let existing = self.issuers.read().get(issuer).cloned();
        match existing {
            Some(slot) => slot,
            None => self.issuers.write().entry(*issuer).or_default().clone(),
        }
    }

    /// The cumulative face value handed over for the issuer; read it before the stake it guards.
    pub fn handoff_mark(&self, issuer: &Address) -> HoprBalance {
        self.issuers
            .read()
            .get(issuer)
            .map_or_else(HoprBalance::zero, |slot| slot.lock().handed_over)
    }

    /// Releases the reservation of the ticket and adds its `face_amount` to the handoff mark, once it was queued.
    ///
    /// A winning ticket whose acknowledgement arrives within the TTL is marked acknowledged via
    /// [`Self::mark_acknowledged`], so if hand-over is delayed past the TTL or never delivered, expiry releases the
    /// reservation without counting it as bad debt. If the reservation already expired into bad debt, the hand-over
    /// reverses that ticket's charge.
    pub fn hand_over(&self, issuer: &Address, epoch: u32, index: u64, face_amount: HoprBalance) {
        let slot = self.slot(issuer);
        let mut slot = slot.lock();
        if let Some(entry) = slot.entries.remove(&(epoch, index)) {
            slot.reserved -= entry.value;
        } else {
            slot.settle_expired((epoch, index));
        }
        slot.handed_over += face_amount;
    }

    /// Marks the reservation of an acknowledged winning ticket, so expiry before [hand-over](Self::hand_over)
    /// releases the reservation without counting it as expired bad debt.
    ///
    /// If the reservation already expired into bad debt, its charge is reversed and the value is restored as an
    /// acknowledged reservation until the hand-over or its next expiry.
    pub fn mark_acknowledged(&self, issuer: &Address, epoch: u32, index: u64) {
        if let Some(slot) = self.issuers.read().get(issuer).cloned() {
            let mut slot = slot.lock();
            if let Some(entry) = slot.entries.get_mut(&(epoch, index)) {
                entry.acknowledged = true;
            } else if let Some(value) = slot.settle_expired((epoch, index)) {
                let now = Instant::now();
                slot.entries.insert(
                    (epoch, index),
                    ReservationEntry {
                        value,
                        acknowledged: true,
                    },
                );
                slot.order.push_back((now, (epoch, index)));
                slot.reserved += value;
            }
        }
    }

    /// Atomically reserves `expected_value` for the ticket `(issuer, epoch, index)`.
    ///
    /// Succeeds iff the index was not used yet, which a later release or expiry does not undo, and `face_amount` fits
    /// into `stake` minus what is already reserved, minus the issuer's expired-unacknowledged bad debt, and minus
    /// what was handed over since `mark` ([`Self::handoff_mark`], read before `stake`), which `stake` may or may not
    /// already include; counting it twice is the conservative direction.
    ///
    /// Expired reservations are moved to the issuer's bad-debt bucket before the checks. The issuer is refused first
    /// when its bad debt is above the configured limit (a clear [`ReserveError::BadDebtExceeded`] regardless of the
    /// remaining stake), and then when the face value does not fit.
    #[allow(clippy::too_many_arguments)]
    pub fn try_reserve(
        &self,
        issuer: &Address,
        epoch: u32,
        index: u64,
        expected_value: HoprBalance,
        face_amount: HoprBalance,
        stake: HoprBalance,
        mark: HoprBalance,
    ) -> Result<(), ReserveError> {
        let slot = self.slot(issuer);
        let mut slot = slot.lock();
        // Taken under the lock, so that `order` stays time-ordered and the lock wait does not eat into the TTL.
        let now = Instant::now();
        slot.prune(now, self.ttl);

        if slot.window.as_ref().is_some_and(|w| !w.is_fresh(epoch, index)) {
            return Err(ReserveError::IndexUsed);
        }

        if slot.expired_unacked > self.max_expired_unacked {
            tracing::warn!(
                %issuer,
                debt = %slot.expired_unacked,
                limit = %self.max_expired_unacked,
                "issuer exceeded expired-unacknowledged bad-debt limit"
            );
            return Err(ReserveError::BadDebtExceeded {
                debt: slot.expired_unacked,
                limit: self.max_expired_unacked,
            });
        }

        let available = stake - slot.reserved - slot.expired_unacked - (slot.handed_over - mark);
        if face_amount > available {
            return Err(ReserveError::Insufficient(available));
        }

        let key = (epoch, index);
        match slot.window.as_mut() {
            Some(window) => window.record(epoch, index),
            None => slot.window = Some(ReplayWindow::new(epoch, index)),
        }
        slot.entries.insert(
            key,
            ReservationEntry {
                value: expected_value,
                acknowledged: false,
            },
        );
        slot.order.push_back((now, key));
        slot.reserved += expected_value;
        Ok(())
    }

    /// Releases the reservation of the ticket `(issuer, epoch, index)`, if any.
    ///
    /// If the reservation already expired into bad debt, the release reverses that ticket's charge.
    pub fn release(&self, issuer: &Address, epoch: u32, index: u64) {
        if let Some(slot) = self.issuers.read().get(issuer).cloned() {
            let mut slot = slot.lock();
            if let Some(entry) = slot.entries.remove(&(epoch, index)) {
                slot.reserved -= entry.value;
            } else {
                slot.settle_expired((epoch, index));
            }
        }
    }

    /// The currently reserved value of the issuer (expired reservations are pruned first).
    pub fn reserved(&self, issuer: &Address) -> HoprBalance {
        self.issuers
            .read()
            .get(issuer)
            .cloned()
            .map_or_else(HoprBalance::zero, |slot| {
                let mut slot = slot.lock();
                slot.prune(Instant::now(), self.ttl);
                slot.reserved
            })
    }

    /// The cumulative expected value of expired unacknowledged tickets of the issuer (expired reservations are pruned
    /// first).
    pub fn expired_unacked(&self, issuer: &Address) -> HoprBalance {
        self.issuers
            .read()
            .get(issuer)
            .cloned()
            .map_or_else(HoprBalance::zero, |slot| {
                let mut slot = slot.lock();
                slot.prune(Instant::now(), self.ttl);
                slot.expired_unacked
            })
    }

    /// Alias for [`Self::expired_unacked`].
    pub fn bad_debt(&self, issuer: &Address) -> HoprBalance {
        self.expired_unacked(issuer)
    }
}

#[cfg(test)]
mod tests {

    use std::collections::HashSet;

    use rstest::rstest;

    use super::*;

    fn bal(v: u64) -> HoprBalance {
        HoprBalance::from(v)
    }

    /// Reserves a zero-value ticket against a large stake, so that only the replay window decides.
    fn reserve(ledger: &UnackedValueLedger, issuer: &Address, epoch: u32, index: u64) -> Result<(), ReserveError> {
        ledger.try_reserve(issuer, epoch, index, bal(0), bal(0), bal(100), bal(0))
    }

    #[test]
    fn reserve_accumulates_and_rejects_when_face_value_does_not_fit() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(40), bal(100), bal(100), bal(0))
                .is_ok()
        );
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(40), bal(60), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(ledger.reserved(&issuer), bal(80));
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 3, bal(40), bal(21), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(20)))
        );
        assert_eq!(ledger.reserved(&issuer), bal(80));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 3, bal(10), bal(20), bal(100), bal(0))
                .is_ok()
        );
    }

    #[test]
    fn release_frees_the_reservation() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(100), bal(100), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(0)))
        );
        ledger.release(&issuer, 1, 1);
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
        // Releasing an unknown key is a no-op.
        ledger.release(&issuer, 1, 99);
        ledger.release(&Address::from([9u8; 20]), 1, 1);
        assert_eq!(ledger.reserved(&issuer), bal(10));
    }

    #[test]
    fn reservations_expire_into_bad_debt_and_are_not_reused() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(100), bal(10));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(100), bal(100), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(0)))
        );
        std::thread::sleep(Duration::from_millis(150));

        // The reservation is no longer reserved: it is bad debt, and still counts against the stake.
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert_eq!(ledger.expired_unacked(&issuer), bal(100));
        assert_eq!(ledger.bad_debt(&issuer), bal(100));
        // Debt above the limit is refused with a clear error before the stake check.
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0)),
            Err(ReserveError::BadDebtExceeded {
                debt: bal(100),
                limit: bal(10),
            })
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(150), bal(0)),
            Err(ReserveError::BadDebtExceeded {
                debt: bal(100),
                limit: bal(10),
            })
        );
        assert_eq!(ledger.reserved(&issuer), bal(0));

        // With a higher limit the bad debt stays counted against the available stake: 150 - 100 = 50.
        let generous = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(100), bal(200));
        assert!(
            generous
                .try_reserve(&issuer, 1, 1, bal(100), bal(100), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            generous.try_reserve(&issuer, 1, 2, bal(10), bal(60), bal(150), bal(0)),
            Err(ReserveError::Insufficient(bal(50)))
        );
        assert!(
            generous
                .try_reserve(&issuer, 1, 2, bal(10), bal(50), bal(150), bal(0))
                .is_ok()
        );
        assert_eq!(generous.expired_unacked(&issuer), bal(100));
        assert_eq!(generous.reserved(&issuer), bal(10));
    }

    #[test]
    fn acknowledged_win_expires_without_bad_debt_and_hand_over_still_advances_the_mark() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(80), bal(10));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(20), bal(20), bal(100), bal(0))
                .is_ok()
        );
        ledger.mark_acknowledged(&issuer, 1, 1);
        assert_eq!(
            ledger.reserved(&issuer),
            bal(20),
            "an acknowledged win stays reserved until its hand-over or expiry"
        );

        std::thread::sleep(Duration::from_millis(130));
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert_eq!(
            ledger.expired_unacked(&issuer),
            bal(0),
            "an acknowledged winning ticket must not expire into bad debt when hand-over is late or lost"
        );

        ledger.hand_over(&issuer, 1, 1, bal(20));
        assert_eq!(ledger.handoff_mark(&issuer), bal(20));
        assert_eq!(ledger.expired_unacked(&issuer), bal(0));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok(),
            "the issuer must remain usable after an acknowledged win expires before hand-over"
        );
    }

    #[test]
    fn late_release_reverses_only_the_settled_tickets_bad_debt() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(80), bal(100));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(20), bal(20), bal(100), bal(0))
                .is_ok()
        );
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(130));
        assert_eq!(ledger.expired_unacked(&issuer), bal(30));

        // A late losing acknowledgement (or drop) of ticket 1 must reverse only ticket 1's charge.
        ledger.release(&issuer, 1, 1);
        assert_eq!(ledger.expired_unacked(&issuer), bal(10));

        // A late hand-over of ticket 2 reverses its charge and advances the hand-off mark.
        ledger.hand_over(&issuer, 1, 2, bal(10));
        assert_eq!(ledger.expired_unacked(&issuer), bal(0));
        assert_eq!(ledger.handoff_mark(&issuer), bal(10));
    }

    #[test]
    fn expired_charge_eviction_keeps_the_most_recently_expired_tickets() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_secs(60), bal(10_000));
        let issuer = Address::from([1u8; 20]);

        // Reserve in descending index order so that the lowest index expires last, after the tracking capacity is full.
        for index in (0..=MAX_TRACKED_EXPIRED_CHARGES as u64).rev() {
            assert_eq!(
                ledger.try_reserve(&issuer, 1, index, bal(1), bal(1), bal(10_000), bal(0)),
                Ok(()),
                "index {index}"
            );
        }
        {
            let slot = ledger.slot(&issuer);
            let mut slot = slot.lock();
            slot.prune(Instant::now() + ledger.ttl + Duration::from_millis(1), ledger.ttl);
            assert_eq!(slot.expired_unacked, bal(MAX_TRACKED_EXPIRED_CHARGES as u64 + 1));
        }

        // The newest expired charge (index 0) must remain reversible; the oldest one (index 4096) was evicted and
        // stays in the bad-debt bucket.
        ledger.release(&issuer, 1, 0);
        assert_eq!(ledger.expired_unacked(&issuer), bal(MAX_TRACKED_EXPIRED_CHARGES as u64));
        ledger.release(&issuer, 1, MAX_TRACKED_EXPIRED_CHARGES as u64);
        assert_eq!(ledger.expired_unacked(&issuer), bal(MAX_TRACKED_EXPIRED_CHARGES as u64));
    }

    #[test]
    fn late_winning_acknowledgement_reverses_bad_debt_and_keeps_the_reservation() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(80), bal(10));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(20), bal(20), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(130));
        assert_eq!(ledger.expired_unacked(&issuer), bal(20));

        // The acknowledgement resolved after the reservation expired: reverse the debt, but keep the value
        // counted as reserved until its hand-over (or until the acknowledged reservation expires).
        ledger.mark_acknowledged(&issuer, 1, 1);
        assert_eq!(ledger.expired_unacked(&issuer), bal(0));
        assert_eq!(ledger.reserved(&issuer), bal(20));

        std::thread::sleep(Duration::from_millis(130));
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert_eq!(ledger.expired_unacked(&issuer), bal(0));
        ledger.hand_over(&issuer, 1, 1, bal(20));
        assert_eq!(ledger.handoff_mark(&issuer), bal(20));
    }

    #[test]
    fn release_and_hand_over_do_not_create_bad_debt() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(80), bal(10));
        let issuer = Address::from([1u8; 20]);

        for (index, hand_over) in [(1u64, false), (2, true)] {
            assert!(
                ledger
                    .try_reserve(&issuer, 1, index, bal(20), bal(20), bal(100), bal(0))
                    .is_ok()
            );
            if hand_over {
                ledger.hand_over(&issuer, 1, index, bal(20));
            } else {
                ledger.release(&issuer, 1, index);
            }
        }
        // Both are settled before the TTL; nothing turns into bad debt.
        std::thread::sleep(Duration::from_millis(130));
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert_eq!(ledger.expired_unacked(&issuer), bal(0));
        assert_eq!(ledger.handoff_mark(&issuer), bal(20));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 3, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
    }

    #[test]
    fn bad_debt_is_tracked_across_channel_epochs() {
        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(60), bal(15));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(20), bal(20), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(110));
        assert_eq!(ledger.expired_unacked(&issuer), bal(20));

        // A new epoch does not reset the issuer's bad debt, and its replay window starts fresh.
        assert_eq!(
            ledger.try_reserve(&issuer, 2, 0, bal(5), bal(5), bal(100), bal(0)),
            Err(ReserveError::BadDebtExceeded {
                debt: bal(20),
                limit: bal(15),
            })
        );
        assert_eq!(ledger.expired_unacked(&issuer), bal(20));

        let ledger = UnackedValueLedger::new_with_bad_debt_limit(Duration::from_millis(60), bal(100));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(20), bal(20), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(110));
        assert!(
            ledger
                .try_reserve(&issuer, 2, 0, bal(5), bal(5), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(ledger.expired_unacked(&issuer), bal(20));
        assert_eq!(ledger.reserved(&issuer), bal(5));
    }

    #[test]
    fn used_index_is_refused_and_adds_nothing() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0)),
            Err(ReserveError::IndexUsed)
        );
        assert_eq!(ledger.reserved(&issuer), bal(30));
    }

    #[test]
    fn dropped_guard_releases_and_disarmed_guard_keeps() {
        let ledger = Arc::new(UnackedValueLedger::new(Duration::from_secs(60)));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        drop(IncomingReservationGuard::new(ledger.clone(), issuer, 1, 1));
        assert_eq!(ledger.reserved(&issuer), bal(0));

        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        IncomingReservationGuard::new(ledger.clone(), issuer, 1, 2).disarm();
        assert_eq!(ledger.reserved(&issuer), bal(30));
    }

    #[test]
    fn concurrent_reservations_never_exceed_the_stake() {
        let ledger = Arc::new(UnackedValueLedger::new(Duration::from_secs(60)));
        let issuer = Address::from([1u8; 20]);

        // 8 threads x 50 distinct keys of value 1 against a stake of 100
        let accepted: usize = (0..8u64)
            .map(|t| {
                let ledger = ledger.clone();
                std::thread::spawn(move || {
                    (0..50u64)
                        .filter(|i| {
                            ledger
                                .try_reserve(&issuer, 1, t * 50 + i, bal(1), bal(1), bal(100), bal(0))
                                .is_ok()
                        })
                        .count()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .sum();

        assert_eq!(accepted, 100);
        assert_eq!(ledger.reserved(&issuer), bal(100));
    }

    #[test]
    fn issuers_are_isolated() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);

        assert!(
            ledger
                .try_reserve(&a, 1, 1, bal(100), bal(100), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(
            ledger.try_reserve(&a, 1, 2, bal(1), bal(1), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(0)))
        );
        assert!(
            ledger
                .try_reserve(&b, 1, 1, bal(100), bal(100), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(ledger.reserved(&a), bal(100));
        assert_eq!(ledger.reserved(&b), bal(100));
    }

    #[test]
    fn stake_read_after_insert_still_sees_the_reservation() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(60), bal(60), bal(100), bal(0))
                .is_ok()
        );
        // W is queued (stake reduced to 40) but not yet handed over: it is counted twice, never zero times.
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(40), bal(0)),
            Err(ReserveError::Insufficient(bal(0)))
        );
        assert_eq!(ledger.handoff_mark(&issuer), bal(0));
    }

    #[test]
    fn release_does_not_bump_the_handoff_counter() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
        ledger.release(&issuer, 1, 1);
        assert_eq!(ledger.handoff_mark(&issuer), bal(0));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
    }

    #[test]
    fn handoffs_since_the_mark_are_subtracted_from_the_stake() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        let mark = ledger.handoff_mark(&issuer);
        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(60), bal(60), bal(100), mark)
                .is_ok()
        );
        ledger.hand_over(&issuer, 1, 1, bal(60));
        assert_eq!(ledger.handoff_mark(&issuer), bal(60));

        // Stale stake 100 with the old mark.
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(60), bal(60), bal(100), mark),
            Err(ReserveError::Insufficient(bal(40)))
        );
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(30), bal(30), bal(100), mark)
                .is_ok()
        );
        ledger.release(&issuer, 1, 2);
        // Fresh stake 40 with the current mark gives the same verdict.
        let mark = ledger.handoff_mark(&issuer);
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 3, bal(60), bal(60), bal(40), mark),
            Err(ReserveError::Insufficient(bal(40)))
        );
        assert!(
            ledger
                .try_reserve(&issuer, 1, 3, bal(30), bal(30), bal(40), mark)
                .is_ok()
        );
    }

    #[test]
    fn several_handoffs_since_the_mark_are_all_subtracted_without_underflow() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        let mark = ledger.handoff_mark(&issuer);
        for index in 0..3 {
            ledger.hand_over(&issuer, 1, index, bal(20));
        }
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 9, bal(41), bal(41), bal(100), mark),
            Err(ReserveError::Insufficient(bal(40)))
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 9, bal(1), bal(1), bal(50), mark),
            Err(ReserveError::Insufficient(bal(0)))
        );
    }

    #[test]
    fn hand_over_of_an_unknown_reservation_still_advances_the_mark() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        ledger.hand_over(&issuer, 1, 1, bal(25));
        assert_eq!(ledger.handoff_mark(&issuer), bal(25));
        assert_eq!(ledger.reserved(&issuer), bal(0));
    }

    #[test]
    fn release_does_not_advance_the_handoff_mark() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
        ledger.release(&issuer, 1, 1);
        assert_eq!(ledger.handoff_mark(&issuer), bal(0));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
    }

    #[test]
    fn used_index_stays_refused_after_release_hand_over_and_ttl() {
        let ledger = UnackedValueLedger::new(Duration::from_millis(50));
        let issuer = Address::from([1u8; 20]);

        for index in [1, 2, 3] {
            assert_eq!(reserve(&ledger, &issuer, 1, index), Ok(()));
        }
        ledger.release(&issuer, 1, 1);
        ledger.hand_over(&issuer, 1, 2, bal(0));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(ledger.reserved(&issuer), bal(0));

        for index in [1, 2, 3] {
            assert_eq!(reserve(&ledger, &issuer, 1, index), Err(ReserveError::IndexUsed));
        }
    }

    #[rstest]
    #[case::inside_one_word(&[5, 3, 4, 0, 63, 1])]
    #[case::across_words(&[130, 63, 64, 65, 127, 128, 129, 0])]
    #[case::across_the_ring_seam(&[4160, 4159, 4096, 4095, 4161, 3200])]
    fn reordered_indices_are_accepted_once_each(#[case] indices: &[u64]) {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        for &index in indices {
            assert_eq!(reserve(&ledger, &issuer, 1, index), Ok(()), "index {index}");
        }
        for &index in indices {
            assert_eq!(
                reserve(&ledger, &issuer, 1, index),
                Err(ReserveError::IndexUsed),
                "index {index}"
            );
        }
    }

    #[test]
    fn oldest_index_in_the_ring_is_accepted_and_the_first_outside_is_refused() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        // The ring holds the words 1..=65 of the highest index 4160 (word 65): indices 64.. are in, 63 is out.
        assert_eq!(reserve(&ledger, &issuer, 1, 4160), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 1, 63), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, 1, 64), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 1, 64), Err(ReserveError::IndexUsed));
    }

    #[test]
    fn a_jump_beyond_the_window_clears_it_without_false_duplicates() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        for index in 0..200 {
            assert_eq!(reserve(&ledger, &issuer, 1, index), Ok(()));
        }
        let far = 100_000;
        assert_eq!(reserve(&ledger, &issuer, 1, far), Ok(()));
        // Indices of the ring that the old bits would have occupied are still free.
        for index in far - 199..far {
            assert_eq!(reserve(&ledger, &issuer, 1, index), Ok(()), "index {index}");
        }
        assert_eq!(reserve(&ledger, &issuer, 1, 5), Err(ReserveError::IndexUsed));
    }

    #[test]
    fn an_advance_clears_the_words_it_skips_and_keeps_the_others() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert_eq!(reserve(&ledger, &issuer, 1, 5), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 1, 100), Ok(()));
        // Word 65 shares its ring slot with word 0, which held index 5.
        assert_eq!(reserve(&ledger, &issuer, 1, 4200), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 1, 4165), Ok(()));
        // Word 1 is still in the ring and still remembers index 100 but not its neighbour.
        assert_eq!(reserve(&ledger, &issuer, 1, 100), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, 1, 99), Ok(()));
    }

    #[test]
    fn an_epoch_bump_resets_the_window_and_the_old_epoch_is_refused() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert_eq!(reserve(&ledger, &issuer, 1, 10), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 2, 10), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 2, 10), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, 2, 3), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 1, 11), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, 1, 10), Err(ReserveError::IndexUsed));
    }

    #[test]
    fn extreme_epochs_and_indices_do_not_panic() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert_eq!(reserve(&ledger, &issuer, 0, u64::MAX), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 0, u64::MAX), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, 0, u64::MAX - 1), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 0, 0), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &issuer, u32::MAX, 0), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, u32::MAX, u64::MAX), Ok(()));
        assert_eq!(reserve(&ledger, &issuer, 0, 1), Err(ReserveError::IndexUsed));
    }

    #[test]
    fn windows_of_different_issuers_are_independent() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);

        assert_eq!(reserve(&ledger, &a, 5, 1_000_000), Ok(()));
        assert_eq!(reserve(&ledger, &b, 1, 7), Ok(()));
        assert_eq!(reserve(&ledger, &a, 5, 7), Err(ReserveError::IndexUsed));
        assert_eq!(reserve(&ledger, &b, 1, 7), Err(ReserveError::IndexUsed));
    }

    #[test]
    fn insufficient_funds_does_not_use_up_the_index() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert_eq!(
            ledger.try_reserve(&issuer, 1, 1, bal(10), bal(200), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(100)))
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 1, bal(10), bal(10), bal(100), bal(0)),
            Ok(())
        );
        // A refused ticket must not advance the window either.
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 1_000_000, bal(10), bal(200), bal(100), bal(0)),
            Err(ReserveError::Insufficient(bal(90)))
        );
        assert_eq!(reserve(&ledger, &issuer, 1, 2), Ok(()));
    }

    #[test]
    fn concurrent_reservations_of_one_key_succeed_exactly_once() {
        let ledger = Arc::new(UnackedValueLedger::new(Duration::from_secs(60)));
        let issuer = Address::from([1u8; 20]);

        let accepted: usize = (0..16)
            .map(|_| {
                let ledger = ledger.clone();
                std::thread::spawn(move || reserve(&ledger, &issuer, 1, 42).is_ok())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum();

        assert_eq!(accepted, 1);
    }

    /// Compares the window with a set of every accepted index over pseudo-random, mostly nearby indices.
    #[test]
    fn window_agrees_with_a_naive_set_model() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            // splitmix64
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut model = HashSet::new();
        let mut highest = 0u64;
        for step in 0..5000 {
            let index = match next() % 10 {
                // a rare large jump
                0 if step % 500 == 0 => highest + 5_000 + next() % 20_000,
                // mostly close to the highest index, on both sides
                0..=8 => (highest + 300).saturating_sub(next() % 600),
                // sometimes far in the past
                _ => next() % (highest + 1),
            };
            let used = model.contains(&index);
            let guaranteed = index + REPLAY_WINDOW > highest;
            let result = reserve(&ledger, &issuer, 1, index);
            if used {
                assert_eq!(result, Err(ReserveError::IndexUsed), "step {step}: replayed {index}");
            } else if guaranteed {
                assert_eq!(
                    result,
                    Ok(()),
                    "step {step}: fresh {index} refused with highest {highest}"
                );
            }
            if result.is_ok() {
                model.insert(index);
                highest = highest.max(index);
            }
        }
        assert!(model.len() > 1000);
    }
}
