use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use hopr_api::types::primitive::prelude::{Address, HoprBalance};
use parking_lot::{Mutex, RwLock};

/// Reservations of one issuer: lookup by `(epoch, index)` plus insertion order for lazy expiry.
#[derive(Default)]
struct IssuerReservations {
    entries: HashMap<(u32, u64), (Instant, HoprBalance)>,
    order: VecDeque<(Instant, (u32, u64))>,
    reserved: HoprBalance,
    /// Cumulative face value handed over to the ticket manager; monotonic, as slots are never removed.
    handed_over: HoprBalance,
}

impl IssuerReservations {
    fn prune(&mut self, now: Instant, ttl: Duration) {
        while let Some(&(inserted, key)) = self.order.front() {
            if now.saturating_duration_since(inserted) < ttl {
                break;
            }
            self.order.pop_front();
            // Skip records of entries that were released (and possibly re-reserved later).
            if self.entries.get(&key).is_some_and(|(at, _)| *at == inserted)
                && let Some((_, value)) = self.entries.remove(&key)
            {
                self.reserved -= value;
            }
        }
    }
}

/// Why [`UnackedValueLedger::try_reserve`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveError {
    /// The `(issuer, epoch, index)` key is already reserved, i.e. the ticket index is being replayed.
    AlreadyReserved,
    /// The face value does not fit; carries the net available stake (`stake - reserved`).
    Insufficient(HoprBalance),
}

/// Releases a reservation on drop unless [disarmed](Self::disarm), so a failed decode leaves nothing reserved.
pub(crate) struct ReservationGuard<'a> {
    ledger: &'a UnackedValueLedger,
    key: (Address, u32, u64),
    armed: bool,
}

impl<'a> ReservationGuard<'a> {
    pub(crate) fn new(ledger: &'a UnackedValueLedger, issuer: Address, epoch: u32, index: u64) -> Self {
        Self {
            ledger,
            key: (issuer, epoch, index),
            armed: true,
        }
    }

    /// Keeps the reservation.
    pub(crate) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.ledger.release(&self.key.0, self.key.1, self.key.2);
        }
    }
}

/// Tracks the expected value (`amount * win_prob`) of accepted but not yet acknowledged incoming tickets
/// per issuer, so that the funds check of a relay counts them against the channel stake.
///
/// A reservation is released on acknowledgement or expires lazily after the given time-to-live.
pub struct UnackedValueLedger {
    ttl: Duration,
    /// One slot per issuer; bounded by the number of signature-verified incoming channel issuers.
    issuers: RwLock<HashMap<Address, Arc<Mutex<IssuerReservations>>>>,
}

impl UnackedValueLedger {
    /// Creates a ledger whose reservations expire after `ttl`.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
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
    pub fn hand_over(&self, issuer: &Address, epoch: u32, index: u64, face_amount: HoprBalance) {
        let slot = self.slot(issuer);
        let mut slot = slot.lock();
        if let Some((_, value)) = slot.entries.remove(&(epoch, index)) {
            slot.reserved -= value;
        }
        slot.handed_over += face_amount;
    }

    /// Atomically reserves `expected_value` for the ticket `(issuer, epoch, index)`.
    ///
    /// Succeeds iff the key is not reserved yet and `face_amount` fits into `stake` minus what is already
    /// reserved and minus what was handed over since `mark` ([`Self::handoff_mark`], read before `stake`),
    /// which `stake` may or may not already include; counting it twice is the conservative direction.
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

        let key = (epoch, index);
        if slot.entries.contains_key(&key) {
            return Err(ReserveError::AlreadyReserved);
        }

        let available = stake - slot.reserved - (slot.handed_over - mark);
        if face_amount > available {
            return Err(ReserveError::Insufficient(available));
        }

        slot.entries.insert(key, (now, expected_value));
        slot.order.push_back((now, key));
        slot.reserved += expected_value;
        Ok(())
    }

    /// Releases the reservation of the ticket `(issuer, epoch, index)`, if any.
    pub fn release(&self, issuer: &Address, epoch: u32, index: u64) {
        if let Some(slot) = self.issuers.read().get(issuer).cloned() {
            let mut slot = slot.lock();
            if let Some((_, value)) = slot.entries.remove(&(epoch, index)) {
                slot.reserved -= value;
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
}

#[cfg(test)]
mod tests {

    use super::*;

    fn bal(v: u64) -> HoprBalance {
        HoprBalance::from(v)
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
    fn reservations_expire_lazily_after_the_ttl() {
        let ledger = UnackedValueLedger::new(Duration::from_millis(100));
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
        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(ledger.reserved(&issuer), bal(10));
    }

    #[test]
    fn released_and_re_reserved_key_is_not_expired_by_its_old_record() {
        let ledger = UnackedValueLedger::new(Duration::from_millis(200));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(50), bal(50), bal(100), bal(0))
                .is_ok()
        );
        ledger.release(&issuer, 1, 1);
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(50), bal(50), bal(100), bal(0))
                .is_ok()
        );
        std::thread::sleep(Duration::from_millis(120));
        // The first record is past the TTL, the second is not.
        assert_eq!(ledger.reserved(&issuer), bal(50));
    }

    #[test]
    fn duplicate_key_is_refused_and_adds_nothing() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0)),
            Err(ReserveError::AlreadyReserved)
        );
        assert_eq!(ledger.reserved(&issuer), bal(30));
    }

    #[test]
    fn dropped_guard_releases_and_disarmed_guard_keeps() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(
            ledger
                .try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        drop(ReservationGuard::new(&ledger, issuer, 1, 1));
        assert_eq!(ledger.reserved(&issuer), bal(0));

        assert!(
            ledger
                .try_reserve(&issuer, 1, 2, bal(30), bal(30), bal(100), bal(0))
                .is_ok()
        );
        ReservationGuard::new(&ledger, issuer, 1, 2).disarm();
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
}
