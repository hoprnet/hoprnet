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

    /// Atomically reserves `expected_value` for the ticket `(issuer, epoch, index)`.
    ///
    /// Succeeds iff `face_amount` fits into `stake` minus what is already reserved for the issuer;
    /// otherwise returns that net available stake. An already reserved key succeeds and adds nothing.
    pub fn try_reserve(
        &self,
        issuer: &Address,
        epoch: u32,
        index: u64,
        expected_value: HoprBalance,
        face_amount: HoprBalance,
        stake: HoprBalance,
    ) -> Result<(), HoprBalance> {
        let existing = self.issuers.read().get(issuer).cloned();
        let slot = match existing {
            Some(slot) => slot,
            None => self.issuers.write().entry(*issuer).or_default().clone(),
        };

        let now = Instant::now();
        let mut slot = slot.lock();
        slot.prune(now, self.ttl);

        let key = (epoch, index);
        if slot.entries.contains_key(&key) {
            return Ok(());
        }

        let available = stake - slot.reserved;
        if face_amount > available {
            return Err(available);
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

        assert!(ledger.try_reserve(&issuer, 1, 1, bal(40), bal(100), bal(100)).is_ok());
        assert!(ledger.try_reserve(&issuer, 1, 2, bal(40), bal(60), bal(100)).is_ok());
        assert_eq!(ledger.reserved(&issuer), bal(80));
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 3, bal(40), bal(21), bal(100)),
            Err(bal(20))
        );
        assert_eq!(ledger.reserved(&issuer), bal(80));
        assert!(ledger.try_reserve(&issuer, 1, 3, bal(10), bal(20), bal(100)).is_ok());
    }

    #[test]
    fn release_frees_the_reservation() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(ledger.try_reserve(&issuer, 1, 1, bal(100), bal(100), bal(100)).is_ok());
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100)),
            Err(bal(0))
        );
        ledger.release(&issuer, 1, 1);
        assert_eq!(ledger.reserved(&issuer), bal(0));
        assert!(ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100)).is_ok());
        // Releasing an unknown key is a no-op.
        ledger.release(&issuer, 1, 99);
        ledger.release(&Address::from([9u8; 20]), 1, 1);
        assert_eq!(ledger.reserved(&issuer), bal(10));
    }

    #[test]
    fn reservations_expire_lazily_after_the_ttl() {
        let ledger = UnackedValueLedger::new(Duration::from_millis(100));
        let issuer = Address::from([1u8; 20]);

        assert!(ledger.try_reserve(&issuer, 1, 1, bal(100), bal(100), bal(100)).is_ok());
        assert_eq!(
            ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100)),
            Err(bal(0))
        );
        std::thread::sleep(Duration::from_millis(150));
        assert!(ledger.try_reserve(&issuer, 1, 2, bal(10), bal(10), bal(100)).is_ok());
        assert_eq!(ledger.reserved(&issuer), bal(10));
    }

    #[test]
    fn released_and_re_reserved_key_is_not_expired_by_its_old_record() {
        let ledger = UnackedValueLedger::new(Duration::from_millis(200));
        let issuer = Address::from([1u8; 20]);

        assert!(ledger.try_reserve(&issuer, 1, 1, bal(50), bal(50), bal(100)).is_ok());
        ledger.release(&issuer, 1, 1);
        std::thread::sleep(Duration::from_millis(120));
        assert!(ledger.try_reserve(&issuer, 1, 1, bal(50), bal(50), bal(100)).is_ok());
        std::thread::sleep(Duration::from_millis(120));
        // The first record is past the TTL, the second is not.
        assert_eq!(ledger.reserved(&issuer), bal(50));
    }

    #[test]
    fn duplicate_key_adds_nothing() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let issuer = Address::from([1u8; 20]);

        assert!(ledger.try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100)).is_ok());
        assert!(ledger.try_reserve(&issuer, 1, 1, bal(30), bal(30), bal(100)).is_ok());
        assert_eq!(ledger.reserved(&issuer), bal(30));
    }

    #[test]
    fn issuers_are_isolated() {
        let ledger = UnackedValueLedger::new(Duration::from_secs(60));
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);

        assert!(ledger.try_reserve(&a, 1, 1, bal(100), bal(100), bal(100)).is_ok());
        assert_eq!(ledger.try_reserve(&a, 1, 2, bal(1), bal(1), bal(100)), Err(bal(0)));
        assert!(ledger.try_reserve(&b, 1, 1, bal(100), bal(100), bal(100)).is_ok());
        assert_eq!(ledger.reserved(&a), bal(100));
        assert_eq!(ledger.reserved(&b), bal(100));
    }
}
