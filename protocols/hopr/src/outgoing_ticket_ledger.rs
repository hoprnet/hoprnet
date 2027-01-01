use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU8,
    sync::Arc,
    time::{Duration, Instant},
};

use hopr_api::{
    chain::ChannelEntry,
    tickets::TicketFactory,
    types::{
        crypto::prelude::{HalfKeyChallenge, OffchainPublicKey},
        internal::prelude::*,
        primitive::prelude::*,
    },
};
use parking_lot::Mutex;

use crate::HoprProtocolError;

type AckKey = (OffchainPublicKey, HalfKeyChallenge);

/// Default time after which the exposure of an outgoing ticket that was not acknowledged is released.
///
/// Matches the default [`unack_ticket_timeout`](crate::HoprUnacknowledgedTicketProcessorConfig::unack_ticket_timeout)
/// (30 s). The production pipeline configures the ledger with the processor's configured timeout.
pub const DEFAULT_OUTGOING_EXPOSURE_TTL: Duration = Duration::from_secs(30);

/// Identifies an outgoing ticket whose face value is currently charged against its channel's exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutgoingTicketExposure {
    /// Channel the ticket was issued on.
    pub channel_id: ChannelId,
    /// Channel epoch of the ticket.
    pub epoch: u32,
    /// Ticket index.
    pub index: u64,
}

/// Releases the exposure of a signed outgoing packet when it is dropped before being handed to the transport layer.
///
/// The decoder attaches this guard to every forwarded packet that carries a freshly signed multihop ticket. The
/// pipeline [disarms](Self::disarm) it once the packet was accepted by the outgoing transport sink; any path that
/// drops the packet before that (duplicate acknowledgement hint, missing peer id, transport send failure, decode
/// timeout or cancellation) releases the exposure immediately instead of waiting for its TTL. If the packet was
/// handed to the transport but never acknowledged, the ledger's time-based expiry releases it after the TTL.
pub struct OutgoingTicketExposureGuard {
    ledger: Arc<OutgoingTicketLedger>,
    exposure: Option<OutgoingTicketExposure>,
}

impl OutgoingTicketExposureGuard {
    /// Creates a guard that releases `exposure` from `ledger` unless disarmed.
    pub fn new(ledger: Arc<OutgoingTicketLedger>, exposure: OutgoingTicketExposure) -> Self {
        Self {
            ledger,
            exposure: Some(exposure),
        }
    }

    /// The exposure this guard is currently holding, if it was not disarmed yet.
    pub fn exposure(&self) -> Option<OutgoingTicketExposure> {
        self.exposure
    }

    /// Confirms that the packet was handed to the transport layer; the exposure stays charged until the packet is
    /// acknowledged, settled on chain, its epoch changes or its TTL expires.
    pub fn disarm(&mut self) {
        self.exposure = None;
    }
}

impl Drop for OutgoingTicketExposureGuard {
    fn drop(&mut self) {
        if let Some(exposure) = self.exposure.take() {
            self.ledger.release_ticket(&exposure);
        }
    }
}

impl std::fmt::Debug for OutgoingTicketExposureGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutgoingTicketExposureGuard")
            .field("exposure", &self.exposure)
            .finish()
    }
}

struct ExposureEntry {
    amount: HoprBalance,
    /// The next hop and the acknowledgement challenge it will solve when it acknowledges the packet carrying this
    /// ticket. Used to release the exposure when that acknowledgement arrives.
    acknowledgement: Option<AckKey>,
    /// When the ticket was signed; used to release exposure that is never acknowledged.
    issued_at: Instant,
}

struct ChannelExposure {
    channel_id: ChannelId,
    epoch: u32,
    /// Highest ticket index seen on chain for this channel epoch; snapshots below it are stale.
    settled_index: u64,
    /// Last balance observed for this channel epoch, kept so a stale snapshot cannot raise the available capacity.
    last_balance: HoprBalance,
    entries: BTreeMap<u64, ExposureEntry>,
    /// Expiry-ordered index of [`Self::entries`], so pruning visits only expired tickets instead of scanning every
    /// live entry. Kept in sync with `entries` on insert, overwrite, removal and reset.
    expiry: BTreeSet<(Instant, u64)>,
    outstanding: HoprBalance,
    initialized: bool,
}

impl ChannelExposure {
    fn new(channel_id: ChannelId) -> Self {
        Self {
            channel_id,
            epoch: 0,
            settled_index: 0,
            last_balance: HoprBalance::zero(),
            entries: BTreeMap::new(),
            expiry: BTreeSet::new(),
            outstanding: HoprBalance::zero(),
            initialized: false,
        }
    }

    fn exposure(&self, index: u64) -> OutgoingTicketExposure {
        OutgoingTicketExposure {
            channel_id: self.channel_id,
            epoch: self.epoch,
            index,
        }
    }

    /// Replaces the tracked state with a fresh epoch, returning acknowledgement registrations to unregister.
    fn reset(&mut self, epoch: u32, ticket_index: u64, balance: HoprBalance) -> Vec<(AckKey, OutgoingTicketExposure)> {
        let previous_epoch = self.epoch;
        let mut released = Vec::with_capacity(self.entries.len());
        self.expiry.clear();
        for (index, entry) in std::mem::take(&mut self.entries) {
            if let Some(key) = entry.acknowledgement {
                released.push((
                    key,
                    OutgoingTicketExposure {
                        channel_id: self.channel_id,
                        epoch: previous_epoch,
                        index,
                    },
                ));
            }
        }
        self.outstanding = HoprBalance::zero();
        self.epoch = epoch;
        self.settled_index = ticket_index;
        self.last_balance = balance;
        self.initialized = true;
        released
    }

    /// Drops entries whose ticket was signed at least `ttl` ago and was never acknowledged or settled, returning how
    /// many expired and the acknowledgement registrations that must be unregistered.
    fn prune_expired(&mut self, now: Instant, ttl: Duration) -> (usize, Vec<(AckKey, OutgoingTicketExposure)>) {
        let Some(cutoff) = now.checked_sub(ttl) else {
            return (0, Vec::new());
        };
        let expired: Vec<u64> = self
            .expiry
            .range(..=(cutoff, u64::MAX))
            .map(|&(_, index)| index)
            .collect();
        let count = expired.len();
        let mut released = Vec::new();
        for index in expired {
            if let Some(entry) = self.remove(index)
                && let Some(key) = entry.acknowledgement
            {
                released.push((key, self.exposure(index)));
            }
        }
        (count, released)
    }

    /// Drops issued tickets whose index is below the on-chain `ticket_index`: those can no longer be redeemed and are
    /// either settled or neglected. Returns their acknowledgement registrations for unregistration.
    fn prune(&mut self, ticket_index: u64) -> Vec<(AckKey, OutgoingTicketExposure)> {
        let mut released = Vec::new();
        while let Some((&index, _)) = self.entries.first_key_value() {
            if index >= ticket_index {
                break;
            }
            if let Some(entry) = self.remove(index)
                && let Some(key) = entry.acknowledgement
            {
                released.push((key, self.exposure(index)));
            }
        }
        released
    }

    fn insert(&mut self, index: u64, entry: ExposureEntry) -> Option<ExposureEntry> {
        let issued_at = entry.issued_at;
        let amount = entry.amount;
        let previous = self.entries.insert(index, entry);
        if let Some(previous) = &previous {
            self.expiry.remove(&(previous.issued_at, index));
            self.outstanding -= previous.amount;
        }
        self.expiry.insert((issued_at, index));
        self.outstanding += amount;
        previous
    }

    fn remove(&mut self, index: u64) -> Option<ExposureEntry> {
        let entry = self.entries.remove(&index)?;
        self.expiry.remove(&(entry.issued_at, index));
        self.outstanding -= entry.amount;
        Some(entry)
    }
}

fn unregister(
    awaiting_ack: &mut HashMap<AckKey, Vec<OutgoingTicketExposure>>,
    key: &AckKey,
    exposure: &OutgoingTicketExposure,
) {
    if let Some(exposures) = awaiting_ack.get_mut(key) {
        exposures.retain(|registered| registered != exposure);
    }
    if awaiting_ack.get(key).is_some_and(Vec::is_empty) {
        awaiting_ack.remove(key);
    }
}

#[derive(Default)]
struct IssuanceState {
    channels: HashMap<ChannelId, ChannelExposure>,
    /// Reverse index from the acknowledgement a next hop sends to the outgoing ticket exposures it settles.
    awaiting_ack: HashMap<AckKey, Vec<OutgoingTicketExposure>>,
}

/// Per-(outgoing channel, epoch) ledger of the face value of multihop tickets already issued and not yet acknowledged
/// or known to be settled.
///
/// The external [`TicketFactory`] only checks that a single ticket fits the channel balance. A relay forwarding
/// packets could therefore sign several tickets whose face values add up to more than the channel balance. This
/// ledger keeps the cumulative face value of issued multihop tickets per outgoing channel and epoch and refuses to
/// issue another one unless `amount <= channel.balance - outstanding`.
///
/// Exposure is updated atomically with the ticket's creation under one lock, so concurrent decodes cannot both spend
/// the same balance. It is released when:
/// - the packet carrying the ticket is not handed to the transport layer ([`OutgoingTicketExposureGuard`]),
/// - the next hop's acknowledgement for the packet arrives ([`Self::on_acknowledgement`]),
/// - the on-chain ticket index shows the ticket's index was settled or neglected ([`ChannelExposure::prune`]),
/// - the channel epoch changes, which makes the old epoch's tickets unredeemable and resets the exposure,
/// - the ticket is not acknowledged within the ledger TTL ([`Self::new_with_ttl`]), pruned lazily on access.
///
/// Because an acknowledgement releases the exposure before the ticket is necessarily redeemed on chain, this bounds
/// the **unacknowledged in-flight** face value per outgoing channel to the channel balance, not the cumulative
/// lifetime issuance: tickets that were already acknowledged are released so that new tickets can be issued. A
/// colluding next hop that acknowledges every packet can therefore cause more cumulative face value to be issued
/// than the current balance, just as it could by redeeming winning tickets; the balance check itself stays enforced
/// by the ticket factory on settlement. With acknowledgement-based release, a channel funded with exactly one ticket
/// face value allows at most one unacknowledged outgoing ticket at a time, i.e. roughly one packet per acknowledgement
/// round trip. Honest acknowledged traffic can be throttled when acknowledgements are batched; the bound can be
/// scaled by a configurable balance multiplier ([`Self::with_balance_multiplier`], exposed as
/// `HoprCodecConfig::outgoing_exposure_multiplier`, default 1).
///
/// A balance is always read fresh from the supplied [`ChannelEntry`]; a lower balance immediately lowers the available
/// capacity. Stale snapshots for the same epoch (a lower ticket index or balance than already observed) are handled
/// conservatively so they cannot raise the available capacity.
///
/// The ledger is in memory only: after a restart, tickets issued before the restart that have not yet advanced the
/// channel's ticket index are not counted until the next redemption or epoch change.
pub struct OutgoingTicketLedger {
    ttl: Duration,
    /// The cap is `channel.balance * balance_multiplier` (at least 1). Defaults to 1.
    balance_multiplier: u32,
    state: Mutex<IssuanceState>,
}

impl Default for OutgoingTicketLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl OutgoingTicketLedger {
    /// Creates an empty ledger whose unacknowledged tickets expire after [`DEFAULT_OUTGOING_EXPOSURE_TTL`].
    pub fn new() -> Self {
        Self::new_with_ttl(DEFAULT_OUTGOING_EXPOSURE_TTL)
    }

    /// Creates an empty ledger whose unacknowledged tickets expire after `ttl`.
    ///
    /// Expired entries release their exposure on the next access; the production pipeline passes the configured
    /// `unack_ticket_timeout` here.
    pub fn new_with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            balance_multiplier: 1,
            state: Mutex::default(),
        }
    }

    /// Scales the per-channel exposure cap from `channel.balance` to `channel.balance * multiplier`.
    ///
    /// A multiplier of 1 (the default) requires the cumulative unacknowledged face value to fit the channel balance.
    /// Larger values relax the cap to sustain honest throughput when acknowledgements are batched, at the cost of
    /// allowing more issued face value to be redeemable than the current channel balance. Values below 1 are clamped
    /// to 1.
    pub fn with_balance_multiplier(mut self, multiplier: u32) -> Self {
        self.balance_multiplier = multiplier.max(1);
        self
    }

    /// The multiplier applied to the channel balance when computing the exposure cap.
    pub fn balance_multiplier(&self) -> u32 {
        self.balance_multiplier
    }

    /// The time after which an unacknowledged outgoing ticket releases its exposure.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Creates an outgoing multihop ticket through `factory`, after charging its face value to the outgoing channel's
    /// cumulative exposure.
    ///
    /// `acknowledgement` carries the next hop and the acknowledgement challenge it will solve when it acknowledges
    /// the packet; when that acknowledgement arrives, [`Self::on_acknowledgement`] releases the exposure. Pass `None`
    /// when no acknowledgement is expected (the exposure then stays charged until the on-chain state or epoch
    /// releases it).
    ///
    /// The original [`TicketFactory`] error is returned transparently. If the returned builder fails to sign later,
    /// call [`Self::release_ticket`] with the exposure it returned. The factory advances its store's ticket index
    /// before this ledger can refuse the ticket, so a refused ticket leaves a harmless index gap.
    #[allow(clippy::too_many_arguments)]
    pub fn new_multihop_ticket<T: TicketFactory>(
        &self,
        factory: &T,
        channel: &ChannelEntry,
        path_position: NonZeroU8,
        winning_probability: WinningProbability,
        price_per_hop: HoprBalance,
        acknowledgement: Option<AckKey>,
    ) -> Result<(TicketBuilder, OutgoingTicketExposure), HoprProtocolError> {
        let channel_id = *channel.get_id();
        let mut state = self.state.lock();
        let mut slot = state
            .channels
            .remove(&channel_id)
            .unwrap_or_else(|| ChannelExposure::new(channel_id));
        let awaiting_ack = &mut state.awaiting_ack;

        let result = (|| -> Result<(TicketBuilder, OutgoingTicketExposure), HoprProtocolError> {
            // Taken under the lock, so a lock wait does not eat into the TTL.
            let now = Instant::now();
            if slot.initialized {
                if channel.channel_epoch < slot.epoch {
                    return Err(HoprProtocolError::StaleOutgoingChannel(channel_id));
                }
                if channel.channel_epoch > slot.epoch {
                    for (key, exposure) in slot.reset(channel.channel_epoch, channel.ticket_index, channel.balance) {
                        unregister(awaiting_ack, &key, &exposure);
                    }
                }
            } else {
                slot.reset(channel.channel_epoch, channel.ticket_index, channel.balance);
            }

            let (expired, expired_keys) = slot.prune_expired(now, self.ttl);
            for (key, exposure) in expired_keys {
                unregister(awaiting_ack, &key, &exposure);
            }
            if expired > 0 {
                tracing::debug!(
                    %channel_id,
                    expired,
                    "released expired unacknowledged outgoing ticket exposure"
                );
            }

            // A snapshot whose ticket index is behind one already observed for this epoch is stale. Do not let it
            // resurrect spent capacity: prune with the highest index seen and bound the balance by the last one.
            let stale_snapshot = channel.ticket_index < slot.settled_index;
            let effective_index = slot.settled_index.max(channel.ticket_index);
            let effective_balance = if stale_snapshot {
                std::cmp::min(slot.last_balance, channel.balance)
            } else {
                channel.balance
            };
            for (key, exposure) in slot.prune(effective_index) {
                unregister(awaiting_ack, &key, &exposure);
            }
            slot.settled_index = effective_index;
            slot.last_balance = effective_balance;

            let builder = factory
                .new_multihop_ticket(channel, path_position, winning_probability, price_per_hop)
                .map_err(HoprProtocolError::ticket_factory)?;

            // Build a throwaway copy to read the exact face amount and index the factory chose. `TicketBuilder` is
            // `Copy`, so the returned builder is untouched and only the challenge is added by the caller.
            let probe = builder
                .eth_challenge(EthereumChallenge::default())
                .build()
                .map_err(HoprProtocolError::from)?;
            let amount = probe.amount;
            let index = probe.index;

            let exposure_balance = effective_balance * U256::from(self.balance_multiplier);
            let available = exposure_balance - slot.outstanding;
            if amount > available {
                tracing::debug!(
                    %channel_id,
                    channel_epoch = channel.channel_epoch,
                    %amount,
                    %available,
                    exposure_balance = %exposure_balance,
                    balance_multiplier = self.balance_multiplier,
                    outstanding = %slot.outstanding,
                    "outgoing ticket exceeds remaining cumulative channel exposure"
                );
                return Err(HoprProtocolError::OutgoingTicketExposureExceeded { channel_id, amount });
            }

            let exposure = OutgoingTicketExposure {
                channel_id,
                epoch: slot.epoch,
                index,
            };
            if !amount.is_zero() {
                if let Some(previous) = slot.insert(
                    index,
                    ExposureEntry {
                        amount,
                        acknowledgement,
                        issued_at: now,
                    },
                ) && let Some(previous_key) = previous.acknowledgement
                {
                    unregister(awaiting_ack, &previous_key, &exposure);
                }
                if let Some(key) = acknowledgement {
                    awaiting_ack.entry(key).or_default().push(exposure);
                }
            }
            Ok((builder, exposure))
        })();

        state.channels.insert(channel_id, slot);
        result
    }

    /// Releases the exposure of one issued ticket, e.g. when signing its builder failed.
    pub fn release_ticket(&self, exposure: &OutgoingTicketExposure) {
        let mut state = self.state.lock();
        let released = state
            .channels
            .get_mut(&exposure.channel_id)
            .filter(|slot| slot.epoch == exposure.epoch)
            .and_then(|slot| slot.remove(exposure.index))
            .and_then(|entry| entry.acknowledgement);
        if let Some(key) = released {
            unregister(&mut state.awaiting_ack, &key, exposure);
        }
    }

    /// Releases the exposure of the outgoing ticket that `peer` acknowledged by solving `challenge`.
    ///
    /// This only matches the exact pair registered when the ticket was issued; an unknown acknowledgement is ignored.
    pub fn on_acknowledgement(&self, peer: &OffchainPublicKey, challenge: &HalfKeyChallenge) {
        let key = (*peer, *challenge);
        let mut state = self.state.lock();
        let IssuanceState { channels, awaiting_ack } = &mut *state;
        let Some(exposures) = awaiting_ack.remove(&key) else {
            return;
        };
        for exposure in exposures {
            if let Some(slot) = channels
                .get_mut(&exposure.channel_id)
                .filter(|slot| slot.epoch == exposure.epoch)
                && let Some(entry) = slot.remove(exposure.index)
                && let Some(entry_key) = entry.acknowledgement
                && entry_key != key
            {
                // The entry may have been pruned by a newer on-chain state, so its reverse mapping can point elsewhere.
                unregister(awaiting_ack, &entry_key, &exposure);
            }
        }
    }

    /// Cumulative face value currently charged against the given channel id (expired unacknowledged entries are
    /// pruned first).
    pub fn outstanding(&self, channel_id: &ChannelId) -> HoprBalance {
        let mut state = self.state.lock();
        let now = Instant::now();
        let IssuanceState { channels, awaiting_ack } = &mut *state;
        let Some(slot) = channels.get_mut(channel_id) else {
            return HoprBalance::zero();
        };
        let (expired, keys) = slot.prune_expired(now, self.ttl);
        for (key, exposure) in keys {
            unregister(awaiting_ack, &key, &exposure);
        }
        if expired > 0 {
            tracing::debug!(
                %channel_id,
                expired,
                "released expired unacknowledged outgoing ticket exposure"
            );
        }
        slot.outstanding
    }

    /// Sum of the cumulative face values currently charged across all outgoing channels (expired unacknowledged
    /// entries are pruned first).
    pub fn total_outstanding(&self) -> HoprBalance {
        let mut state = self.state.lock();
        let now = Instant::now();
        let IssuanceState { channels, awaiting_ack } = &mut *state;
        let mut expired_total = 0usize;
        for slot in channels.values_mut() {
            let (expired, keys) = slot.prune_expired(now, self.ttl);
            expired_total += expired;
            for (key, exposure) in keys {
                unregister(awaiting_ack, &key, &exposure);
            }
        }
        if expired_total > 0 {
            tracing::debug!(
                expired = expired_total,
                "released expired unacknowledged outgoing ticket exposure"
            );
        }
        channels
            .values()
            .fold(HoprBalance::zero(), |total, slot| total + slot.outstanding)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use hopr_api::types::{crypto::prelude::*, internal::channels::ChannelStatus};
    use hopr_ticket_manager::{HoprTicketFactory, MemoryStore};

    use super::*;

    fn make_channel(epoch: u32, balance: u64, ticket_index: u64) -> anyhow::Result<ChannelEntry> {
        Ok(ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(balance))
            .ticket_index(ticket_index)
            .status(ChannelStatus::Open)
            .epoch(epoch)
            .build()?)
    }

    fn snapshot(base: &ChannelEntry, epoch: u32, balance: u64, ticket_index: u64) -> ChannelEntry {
        let mut channel = *base;
        channel.channel_epoch = epoch;
        channel.balance = HoprBalance::from(balance);
        channel.ticket_index = ticket_index;
        channel
    }

    fn factory() -> HoprTicketFactory<MemoryStore> {
        HoprTicketFactory::new(MemoryStore::default())
    }

    fn position(value: u8) -> NonZeroU8 {
        NonZeroU8::new(value).expect("non-zero path position")
    }

    fn issue(
        ledger: &OutgoingTicketLedger,
        factory: &HoprTicketFactory<MemoryStore>,
        channel: &ChannelEntry,
        ack: Option<AckKey>,
    ) -> Result<(TicketBuilder, OutgoingTicketExposure), HoprProtocolError> {
        ledger.new_multihop_ticket(
            factory,
            channel,
            position(2),
            WinningProbability::ALWAYS,
            HoprBalance::from(10),
            ack,
        )
    }

    #[test]
    fn cumulative_exposure_is_capped_at_the_channel_balance() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;

        let mut indices = Vec::new();
        for _ in 0..3 {
            let (builder, exposure) =
                issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("ticket must fit: {e}"))?;
            indices.push(exposure.index);
            let ticket = builder
                .eth_challenge(EthereumChallenge::default())
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            assert_eq!(HoprBalance::from(10), ticket.amount);
        }
        assert_eq!(vec![0, 1, 2], indices);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));

        let error = issue(&ledger, &factory, &channel, None).expect_err("fourth ticket must be refused");
        assert!(
            matches!(
                error,
                HoprProtocolError::OutgoingTicketExposureExceeded { amount, .. }
                    if amount == HoprBalance::from(10)
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));
        Ok(())
    }

    #[test]
    fn acknowledgement_releases_the_issued_exposure() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 20, 0)?;
        let peer = *OffchainKeypair::random().public();

        let first_ack = HalfKeyChallenge::new(&[7u8; HalfKeyChallenge::SIZE]);
        let second_ack = HalfKeyChallenge::new(&[8u8; HalfKeyChallenge::SIZE]);
        issue(&ledger, &factory, &channel, Some((peer, first_ack)))
            .map_err(|e| anyhow::anyhow!("first ticket: {e}"))?;
        issue(&ledger, &factory, &channel, Some((peer, second_ack)))
            .map_err(|e| anyhow::anyhow!("second ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        // A different acknowledgement does not release anything.
        ledger.on_acknowledgement(&peer, &HalfKeyChallenge::new(&[9u8; HalfKeyChallenge::SIZE]));
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        ledger.on_acknowledgement(&peer, &first_ack);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(10));
        // The acknowledgement is only consumed once.
        ledger.on_acknowledgement(&peer, &first_ack);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(10));
        issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("freed capacity: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));
        Ok(())
    }

    #[test]
    fn releasing_a_duplicate_acknowledgement_key_keeps_the_incumbent_release() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 20, 0)?;
        let peer = *OffchainKeypair::random().public();
        let ack = HalfKeyChallenge::new(&[7u8; HalfKeyChallenge::SIZE]);

        issue(&ledger, &factory, &channel, Some((peer, ack))).map_err(|e| anyhow::anyhow!("first ticket: {e}"))?;
        let (_, duplicate) =
            issue(&ledger, &factory, &channel, Some((peer, ack))).map_err(|e| anyhow::anyhow!("second ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        // The ticket processor rejects the duplicate acknowledgement hint and the pipeline drops its guard.
        ledger.release_ticket(&duplicate);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(10));

        // The incumbent ticket's acknowledgement must still release its exposure.
        ledger.on_acknowledgement(&peer, &ack);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::zero());
        Ok(())
    }

    #[test]
    fn observed_redemption_releases_exposure_and_respects_the_new_balance() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;

        issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("first ticket: {e}"))?;
        issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("second ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        // Index 0 was redeemed on chain: the ticket index advanced past it and the balance dropped by its face value.
        let after_redemption = snapshot(&channel, 1, 20, 1);
        issue(&ledger, &factory, &after_redemption, None)
            .map_err(|e| anyhow::anyhow!("freed exposure must accept a ticket: {e}"))?;
        // Index 1 is still outstanding (10), plus the new index 2 (10), which equals the new balance.
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));
        assert!(matches!(
            issue(&ledger, &factory, &after_redemption, None),
            Err(HoprProtocolError::OutgoingTicketExposureExceeded { .. })
        ));
        Ok(())
    }

    #[test]
    fn balance_change_is_read_fresh_and_stale_snapshots_stay_conservative() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;

        issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("first ticket: {e}"))?;
        // A fresh state after index 0 was redeemed: the balance dropped to 20, index moved to 1.
        let redeemed = snapshot(&channel, 1, 20, 1);
        issue(&ledger, &factory, &redeemed, None).map_err(|e| anyhow::anyhow!("second ticket: {e}"))?;
        // Fill the remaining capacity of the fresh state.
        issue(&ledger, &factory, &redeemed, None).map_err(|e| anyhow::anyhow!("third ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        // A stale snapshot with the old higher balance and lower ticket index must not restore capacity.
        assert!(matches!(
            issue(&ledger, &factory, &channel, None),
            Err(HoprProtocolError::OutgoingTicketExposureExceeded { .. })
        ));
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(20));

        // A genuine top-up on the same epoch and index is read fresh and does raise the capacity.
        let topped_up = snapshot(&channel, 1, 30, 1);
        issue(&ledger, &factory, &topped_up, None).map_err(|e| anyhow::anyhow!("topped-up ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));
        Ok(())
    }

    #[test]
    fn epoch_change_resets_exposure_and_old_epoch_snapshot_is_stale() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let epoch_one = make_channel(1, 30, 0)?;

        for _ in 0..3 {
            issue(&ledger, &factory, &epoch_one, None).map_err(|e| anyhow::anyhow!("epoch one ticket: {e}"))?;
        }
        assert_eq!(ledger.outstanding(epoch_one.get_id()), HoprBalance::from(30));

        // A new epoch makes old tickets unredeemable and starts a fresh exposure budget.
        let epoch_two = snapshot(&epoch_one, 2, 30, 0);
        issue(&ledger, &factory, &epoch_two, None).map_err(|e| anyhow::anyhow!("epoch two ticket: {e}"))?;
        assert_eq!(ledger.outstanding(epoch_one.get_id()), HoprBalance::from(10));

        // A stale snapshot from epoch one must not resurrect the old epoch's budget.
        assert!(matches!(
            issue(&ledger, &factory, &epoch_one, None),
            Err(HoprProtocolError::StaleOutgoingChannel(_))
        ));
        Ok(())
    }

    #[test]
    fn concurrent_issuances_never_exceed_the_channel_balance() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;
        let accepted = Arc::new(AtomicUsize::new(0));

        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let ledger = &ledger;
                    let factory = &factory;
                    let channel = &channel;
                    let accepted = accepted.clone();
                    scope.spawn(move || {
                        for _ in 0..20 {
                            if issue(ledger, factory, channel, None).is_ok() {
                                accepted.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("issuer thread must not panic");
            }
        });

        assert_eq!(3, accepted.load(Ordering::Relaxed));
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));
        Ok(())
    }

    #[test]
    fn path_position_one_still_uses_the_factory_rejection() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;
        let result = ledger.new_multihop_ticket(
            &factory,
            &channel,
            position(1),
            WinningProbability::ALWAYS,
            HoprBalance::from(10),
            None,
        );
        assert!(matches!(result, Err(HoprProtocolError::TicketFactoryError(_))));
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::zero());
        Ok(())
    }

    #[test]
    fn zero_amount_tickets_do_not_accumulate_exposure() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new();
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;
        for _ in 0..5 {
            ledger
                .new_multihop_ticket(
                    &factory,
                    &channel,
                    position(2),
                    WinningProbability::ALWAYS,
                    HoprBalance::zero(),
                    None,
                )
                .map_err(|e| anyhow::anyhow!("zero ticket: {e}"))?;
        }
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::zero());
        Ok(())
    }

    #[test]
    fn unacknowledged_exposure_expires_after_the_ttl_and_does_not_leak_ack_keys() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new_with_ttl(Duration::from_millis(100));
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;
        let peer = *OffchainKeypair::random().public();
        let ack = HalfKeyChallenge::new(&[7u8; HalfKeyChallenge::SIZE]);

        for _ in 0..3 {
            issue(&ledger, &factory, &channel, Some((peer, ack)))
                .map_err(|e| anyhow::anyhow!("ticket must fit: {e}"))?;
        }
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));
        assert!(matches!(
            issue(&ledger, &factory, &channel, None),
            Err(HoprProtocolError::OutgoingTicketExposureExceeded { .. })
        ));

        std::thread::sleep(Duration::from_millis(150));

        // The TTL released the exposure, so the full balance is available again.
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::zero());
        assert_eq!(ledger.total_outstanding(), HoprBalance::zero());
        for _ in 0..3 {
            issue(&ledger, &factory, &channel, None)
                .map_err(|e| anyhow::anyhow!("expired exposure must free capacity: {e}"))?;
        }
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));

        // The expired acknowledgement must not release a newer entry or underflow the exposure.
        ledger.on_acknowledgement(&peer, &ack);
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(30));
        Ok(())
    }

    #[test]
    fn exposure_guard_releases_on_drop_and_keeps_exposure_when_disarmed() -> anyhow::Result<()> {
        let ledger = Arc::new(OutgoingTicketLedger::new());
        let factory = factory();
        let channel = make_channel(1, 20, 0)?;

        let (_, dropped_exposure) =
            issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("first ticket: {e}"))?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(10));
        drop(OutgoingTicketExposureGuard::new(ledger.clone(), dropped_exposure));
        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::zero(),
            "dropping a packet that was not handed to the transport must release its exposure"
        );

        let (_, delivered_exposure) =
            issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("second ticket: {e}"))?;
        let mut guard = OutgoingTicketExposureGuard::new(ledger.clone(), delivered_exposure);
        guard.disarm();
        drop(guard);
        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::from(10),
            "a disarmed guard must leave the delivered ticket's exposure charged"
        );
        Ok(())
    }

    #[test]
    fn balance_multiplier_scales_the_exposure_cap() -> anyhow::Result<()> {
        let ledger = OutgoingTicketLedger::new().with_balance_multiplier(3);
        let factory = factory();
        let channel = make_channel(1, 30, 0)?;
        assert_eq!(3, ledger.balance_multiplier());

        for _ in 0..9 {
            issue(&ledger, &factory, &channel, None).map_err(|e| anyhow::anyhow!("ticket must fit: {e}"))?;
        }
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(90));
        assert!(matches!(
            issue(&ledger, &factory, &channel, None),
            Err(HoprProtocolError::OutgoingTicketExposureExceeded { .. })
        ));

        // A zero multiplier is clamped to 1, preserving the strict balance cap.
        assert_eq!(
            1,
            OutgoingTicketLedger::new()
                .with_balance_multiplier(0)
                .balance_multiplier()
        );
        Ok(())
    }
}
