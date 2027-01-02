use hopr_api::{
    chain::ChainReadChannelOperations,
    types::{crypto::prelude::*, internal::prelude::*},
};
#[cfg(feature = "rayon")]
use hopr_utils::parallelize::cpu::rayon::prelude::*;
use validator::ValidationError;

use crate::{HoprProtocolError, ResolvedAcknowledgement, TicketAcknowledgementError, UnacknowledgedTicketProcessor};

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
        /// Whether per-peer metrics are enabled (disabled by default to avoid cardinality explosion).
        static ref PER_PEER_ENABLED: bool = std::env::var("HOPR_METRICS_UNACK_PER_PEER")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        static ref UNACK_PEERS: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
            "hopr_tickets_unack_peers_total",
            "Number of peers with unacknowledged tickets in cache",
        )
        .unwrap();
        static ref UNACK_TICKETS: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
            "hopr_tickets_unack_tickets_total",
            "Total number of unacknowledged tickets across all peer caches",
        )
        .unwrap();
        static ref UNACK_INSERTIONS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_tickets_unack_insertions_total",
            "Total number of unacknowledged tickets inserted into cache",
        )
        .unwrap();
        static ref UNACK_LOOKUPS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_tickets_unack_lookups_total",
            "Total number of ticket acknowledgement lookups",
        )
        .unwrap();
        static ref UNACK_LOOKUP_MISSES: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_tickets_unack_lookup_misses_total",
            "Total number of ticket lookup failures (unknown ticket)",
        )
        .unwrap();
        static ref UNACK_EVICTIONS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_tickets_unack_evictions_total",
            "Total number of unacknowledged tickets evicted from cache due to TTL or capacity limits",
        )
        .unwrap();
        static ref UNACK_PEER_EVICTIONS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_tickets_unack_peer_evictions_total",
            "Total number of peer caches evicted from the outer unacknowledged ticket cache",
        )
        .unwrap();
        static ref UNACK_TICKETS_PER_PEER: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
            "hopr_tickets_unack_tickets_per_peer",
            "Number of unacknowledged tickets per peer in cache (enable with HOPR_METRICS_UNACK_PER_PEER=1)",
            &["peer"],
        )
        .unwrap();
}

const MIN_UNACK_TICKET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
fn validate_unack_ticket_timeout(timeout: &std::time::Duration) -> Result<(), ValidationError> {
    if timeout < &MIN_UNACK_TICKET_TIMEOUT {
        Err(ValidationError::new("unack_ticket_timeout too low"))
    } else {
        Ok(())
    }
}

fn default_unack_ticket_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(30)
}

fn default_max_unack_tickets() -> usize {
    10_000_000
}

fn default_max_expired_unacked() -> hopr_api::types::primitive::prelude::HoprBalance {
    crate::unacked_value_ledger::default_max_expired_unacked()
}

fn just_true() -> bool {
    true
}

/// Configuration for the [`HoprUnacknowledgedTicketProcessor`].
#[cfg_attr(feature = "serde", cfg_eval::cfg_eval, serde_with::serde_as)]
#[derive(Debug, Clone, Copy, smart_default::SmartDefault, PartialEq, validator::Validate)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct HoprUnacknowledgedTicketProcessorConfig {
    /// Time after which an unacknowledged ticket is considered stale and is removed from the cache.
    ///
    /// If the counterparty does not send an acknowledgement within this period, the ticket is lost forever.
    /// The same period bounds how long the value of an accepted ticket stays reserved; it does not affect replay
    /// protection.
    ///
    /// Default is 30 seconds.
    #[default(default_unack_ticket_timeout())]
    #[validate(custom(function = "validate_unack_ticket_timeout"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_unack_ticket_timeout", with = "humantime_serde")
    )]
    pub unack_ticket_timeout: std::time::Duration,
    /// Maximum number of unacknowledged tickets that can be stored per next hop at any given time.
    ///
    /// When more tickets are received, the oldest ones are discarded and lost forever.
    ///
    /// Default is 10 000 000.
    #[default(default_max_unack_tickets())]
    #[validate(range(min = 100))]
    #[cfg_attr(feature = "serde", serde(default = "default_max_unack_tickets"))]
    pub max_unack_tickets: usize,
    /// Indicates whether to use batch verification algorithm for acknowledgements.
    ///
    /// This has a positive performance impact on higher workloads.
    ///
    /// Default is true.
    #[default(just_true())]
    #[cfg_attr(feature = "serde", serde(default = "just_true"))]
    pub use_batch_verification: bool,
    /// Maximum cumulative expected value of tickets from one issuer that may expire without an acknowledgement
    /// before the node refuses to relay further packets from that issuer.
    ///
    /// Expired reservations are not returned to the available stake; they are accumulated per issuer in a bad-debt
    /// bucket that survives channel epoch changes and close/reopen cycles. While the bucket is below or equal to
    /// this limit and the new ticket fits the remaining stake, the issuer is still relayed. The bucket is not repaid
    /// by unrelated traffic or decayed, though a ticket settled after expiry reverses its own charge, and it is kept
    /// in memory only, so a relay restart clears it; an issuer over the limit is refused until then.
    ///
    /// Default is 1 wxHOPR.
    #[default(default_max_expired_unacked())]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_max_expired_unacked"),
        serde_as(as = "serde_with::DisplayFromStr")
    )]
    pub max_expired_unacked_value: hopr_api::types::primitive::prelude::HoprBalance,
}

/// HOPR-specific implementation of [`UnacknowledgedTicketProcessor`].
#[derive(Clone)]
pub struct HoprUnacknowledgedTicketProcessor<Chain> {
    unacknowledged_tickets:
        moka::sync::Cache<OffchainPublicKey, moka::sync::Cache<HalfKeyChallenge, UnacknowledgedTicket>>,
    /// Expected value of accepted tickets awaiting acknowledgement; shared with the decoder's funds check.
    unacked_value_ledger: std::sync::Arc<crate::UnackedValueLedger>,
    /// Optional exposure ledger shared with the decoder, used to release outgoing exposure on acknowledgements.
    outgoing_ticket_ledger: Option<std::sync::Arc<crate::OutgoingTicketLedger>>,
    chain_api: Chain,
    chain_key: ChainKeypair,
    channels_dst: Hash,
    cfg: HoprUnacknowledgedTicketProcessorConfig,
}

impl<Chain> HoprUnacknowledgedTicketProcessor<Chain> {
    /// Creates a new instance of the HOPR unacknowledged ticket processor.
    pub fn new(
        chain_api: Chain,
        chain_key: ChainKeypair,
        channels_dst: Hash,
        cfg: HoprUnacknowledgedTicketProcessorConfig,
    ) -> Self {
        #[cfg(all(feature = "telemetry", not(test)))]
        {
            lazy_static::initialize(&PER_PEER_ENABLED);
            lazy_static::initialize(&UNACK_PEERS);
            lazy_static::initialize(&UNACK_TICKETS);
            lazy_static::initialize(&UNACK_INSERTIONS);
            lazy_static::initialize(&UNACK_LOOKUPS);
            lazy_static::initialize(&UNACK_LOOKUP_MISSES);
            lazy_static::initialize(&UNACK_EVICTIONS);
            lazy_static::initialize(&UNACK_PEER_EVICTIONS);
            if *PER_PEER_ENABLED {
                lazy_static::initialize(&UNACK_TICKETS_PER_PEER);
            }
        }

        #[allow(unused_mut)]
        let mut builder = moka::sync::Cache::builder()
            .time_to_idle(cfg.unack_ticket_timeout)
            .max_capacity(100_000);

        #[cfg(all(feature = "telemetry", not(test)))]
        {
            builder = builder.eviction_listener(
                |_, value: moka::sync::Cache<HalfKeyChallenge, UnacknowledgedTicket>, cause| {
                    if !matches!(cause, moka::notification::RemovalCause::Replaced) {
                        UNACK_PEERS.decrement(1.0);

                        if matches!(
                            cause,
                            moka::notification::RemovalCause::Expired | moka::notification::RemovalCause::Size
                        ) {
                            UNACK_PEER_EVICTIONS.increment();
                        }
                    }
                    // Explicitly invalidate all inner cache entries so their eviction
                    // listeners fire (decrementing UNACK_TICKETS and per-peer metrics).
                    // Without this, dropping the inner cache silently leaks those metrics.
                    value.invalidate_all();
                    // TODO: Improve the metrics in the module in general, because run_pending_tasks() is lengthy
                    // See https://github.com/hoprnet/hoprnet/issues/8014
                    // value.run_pending_tasks();
                },
            );
        }

        Self {
            unacknowledged_tickets: builder.build(),
            unacked_value_ledger: std::sync::Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
                cfg.unack_ticket_timeout,
                cfg.max_expired_unacked_value,
            )),
            outgoing_ticket_ledger: None,
            chain_api,
            chain_key,
            channels_dst,
            cfg,
        }
    }

    /// Replaces the ledger, so that the owner of the ticket manager queue can
    /// [release](crate::UnackedValueLedger::release) the winning tickets it has queued; the decoder must be given
    /// the same instance.
    ///
    /// Without such an owner a win stays reserved until the ledger TTL, which fails closed.
    pub fn with_unacked_value_ledger(mut self, ledger: std::sync::Arc<crate::UnackedValueLedger>) -> Self {
        self.unacked_value_ledger = ledger;
        self
    }

    /// The ledger of unacknowledged ticket values, to be shared with the [`HoprDecoder`](crate::HoprDecoder).
    pub fn unacked_value_ledger(&self) -> std::sync::Arc<crate::UnackedValueLedger> {
        self.unacked_value_ledger.clone()
    }

    /// Shares the outgoing-ticket exposure ledger with the decoder, so acknowledgements received by this processor
    /// release the exposure of the outgoing tickets they confirm.
    pub fn with_outgoing_ticket_ledger(mut self, ledger: std::sync::Arc<crate::OutgoingTicketLedger>) -> Self {
        self.outgoing_ticket_ledger = Some(ledger);
        self
    }
}

#[async_trait::async_trait]
impl<Chain> UnacknowledgedTicketProcessor for HoprUnacknowledgedTicketProcessor<Chain>
where
    Chain: ChainReadChannelOperations + Send + Sync,
{
    type Error = HoprProtocolError;

    #[tracing::instrument(skip(self, next_hop, challenge, ticket), level = "trace", fields(next_hop = next_hop.to_peerid_str()))]
    fn insert_unacknowledged_ticket(
        &self,
        next_hop: &OffchainPublicKey,
        challenge: HalfKeyChallenge,
        ticket: UnacknowledgedTicket,
    ) -> Result<(), Self::Error> {
        tracing::trace!(%ticket, "received unacknowledged ticket");

        // The ticket's key, for releasing the decoder's reservation if the ticket is refused below.
        let issuer = *ticket.ticket.verified_issuer();
        let channel_epoch = ticket.verified_ticket().channel_epoch;
        let index = ticket.verified_ticket().index;

        let awaiting = self.unacknowledged_tickets.get_with_by_ref(next_hop, || {
            // LRU so that, at capacity, the oldest unacknowledged tickets are discarded (they are the
            // least likely to still be acknowledged): moka's default TinyLFU would instead refuse the
            // newest ones.
            #[allow(unused_mut)]
            let mut builder = moka::sync::Cache::builder()
                .time_to_live(self.cfg.unack_ticket_timeout)
                .max_capacity(self.cfg.max_unack_tickets as u64)
                .eviction_policy(moka::policy::EvictionPolicy::lru());

            #[cfg(all(feature = "telemetry", not(test)))]
            {
                UNACK_PEERS.increment(1.0);

                let next_hop = *next_hop;
                builder = builder.eviction_listener(move |_, _, cause| {
                    let peer_id = PER_PEER_ENABLED.then(|| next_hop.to_peerid_str());
                    UNACK_TICKETS.decrement(1.0);
                    UNACK_TICKETS_PER_PEER.decrement(&[peer_id.as_deref().unwrap_or("redacted")], 1.0);

                    // Only count Expired/Size removals as evictions (not Explicit or Replaced)
                    if matches!(
                        cause,
                        moka::notification::RemovalCause::Expired | moka::notification::RemovalCause::Size
                    ) {
                        UNACK_EVICTIONS.increment();
                    }
                });
            }

            builder.build()
        });

        // The acknowledgement lookup is keyed by the challenge alone, so a sender reusing the same
        // acknowledgement hint across different tickets would overwrite the earlier unacknowledged
        // tickets and leave only the latest redeemable. Reject such collisions atomically.
        if !awaiting.entry_by_ref(&challenge).or_insert_with(|| ticket).is_fresh() {
            tracing::debug!(%challenge, channel_epoch, index, "duplicate acknowledgement challenge rejected");
            // The decoder reserved this very key for the packet being rejected.
            // Its index stays used in the ledger's replay window, as after any other failure.
            self.unacked_value_ledger.release(&issuer, channel_epoch, index);
            return Err(HoprProtocolError::InvalidState("duplicate acknowledgement challenge"));
        }
        drop(awaiting);

        #[cfg(all(feature = "telemetry", not(test)))]
        {
            let peer_id = PER_PEER_ENABLED.then(|| next_hop.to_peerid_str());
            UNACK_INSERTIONS.increment();
            UNACK_TICKETS.increment(1.0);
            UNACK_TICKETS_PER_PEER.increment(&[peer_id.as_deref().unwrap_or("redacted")], 1.0);
        }

        Ok(())
    }

    fn drop_unforwarded_ticket(
        &self,
        next_hop: &OffchainPublicKey,
        challenge: HalfKeyChallenge,
        ticket: &UnacknowledgedTicket,
    ) {
        // The decoder reserved this very key for the packet being dropped; nothing was forwarded, so no
        // acknowledgement can arrive and the reservation must not expire into the issuer's bad debt.
        self.unacked_value_ledger.release(
            ticket.ticket.verified_issuer(),
            ticket.verified_ticket().channel_epoch,
            ticket.verified_ticket().index,
        );
        if let Some(awaiting) = self.unacknowledged_tickets.get(next_hop) {
            awaiting.remove(&challenge);
        }
    }

    #[tracing::instrument(skip_all, level = "trace", fields(peer = peer.to_peerid_str()))]
    fn acknowledge_tickets(
        &self,
        peer: OffchainPublicKey,
        acks: Vec<Acknowledgement>,
    ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>> {
        let Some((awaiting_ack_from_peer, half_keys_challenges)) =
            hopr_protocol_pix::ack_verify::verify_expected_acknowledgements(
                peer,
                acks,
                &self.unacknowledged_tickets,
                self.cfg.use_batch_verification,
            )
        else {
            return Err(TicketAcknowledgementError::UnexpectedAcknowledgement);
        };

        // Losses and errors free the reserved value. A win is marked acknowledged and keeps its reservation until
        // hand-over, because the winning ticket reaches the ticket manager queue (which the stake lookup subtracts)
        // only later, via an event channel; expiry before hand-over releases it without bad debt.
        let release = |ticket: &UnacknowledgedTicket| {
            self.unacked_value_ledger.release(
                ticket.ticket.verified_issuer(),
                ticket.verified_ticket().channel_epoch,
                ticket.verified_ticket().index,
            )
        };

        // Find all the tickets that we're awaiting acknowledgement for
        let mut unack_tickets = Vec::with_capacity(half_keys_challenges.len());
        for (half_key, challenge) in half_keys_challenges {
            #[cfg(all(feature = "telemetry", not(test)))]
            UNACK_LOOKUPS.increment();

            // The acknowledgement from `peer` also settles the outgoing ticket that carried the matching
            // acknowledgement challenge, if the ledger tracks one.
            if let Some(ledger) = &self.outgoing_ticket_ledger {
                ledger.on_acknowledgement(&peer, &challenge);
            }

            let Some(unack_ticket) = awaiting_ack_from_peer.remove(&challenge) else {
                #[cfg(all(feature = "telemetry", not(test)))]
                UNACK_LOOKUP_MISSES.increment();
                tracing::trace!(%challenge, "received acknowledgement for unknown ticket");
                continue;
            };

            let issuer_channel = match self
                .chain_api
                .channel_by_parties(unack_ticket.ticket.verified_issuer(), self.chain_key.as_ref())
            {
                Ok(Some(channel)) => {
                    if channel.channel_epoch != unack_ticket.verified_ticket().channel_epoch {
                        tracing::error!(%unack_ticket, "received acknowledgement for ticket issued in a different epoch");
                        release(&unack_ticket);
                        continue;
                    }
                    channel
                }
                Ok(None) => {
                    tracing::error!(%unack_ticket, "received acknowledgement for ticket issued for unknown channel");
                    release(&unack_ticket);
                    continue;
                }
                Err(error) => {
                    tracing::error!(%error, %unack_ticket, "failed to resolve channel for unacknowledged ticket");
                    release(&unack_ticket);
                    continue;
                }
            };

            unack_tickets.push((issuer_channel, half_key, unack_ticket));
        }

        #[cfg(feature = "rayon")]
        let iter = unack_tickets.into_par_iter();

        #[cfg(not(feature = "rayon"))]
        let iter = unack_tickets.into_iter();

        Ok(iter
            .filter_map(|(channel, half_key, unack_ticket)| {
                // This explicitly checks whether the acknowledgement
                // solves the challenge on the ticket.
                // It must be done before we check that the ticket is winning,
                // which is a lengthy operation and should not be done for
                // bogus unacknowledged tickets
                let Ok(ack_ticket) = unack_ticket.acknowledge(&half_key) else {
                    tracing::error!(%unack_ticket, "failed to acknowledge ticket");
                    release(&unack_ticket);
                    return None;
                };

                // This operation checks if the ticket is winning, and if it is, it
                // turns it into a redeemable ticket.
                match ack_ticket.into_redeemable(&self.chain_key, &self.channels_dst) {
                    Ok(redeemable) => {
                        tracing::trace!(%channel, "found winning ticket");
                        // An acknowledged win is no longer unacknowledged: if hand-over is late or never
                        // delivered, its reservation expiry must not become bad debt.
                        self.unacked_value_ledger.mark_acknowledged(
                            unack_ticket.ticket.verified_issuer(),
                            unack_ticket.verified_ticket().channel_epoch,
                            unack_ticket.verified_ticket().index,
                        );
                        Some(ResolvedAcknowledgement::RelayingWin(Box::new(redeemable)))
                    }
                    Err(CoreTypesError::TicketNotWinning) => {
                        tracing::trace!(%channel, "found losing ticket");
                        release(&unack_ticket);
                        Some(ResolvedAcknowledgement::RelayingLoss(*channel.get_id()))
                    }
                    Err(error) => {
                        tracing::error!(%error, %channel, "error when acknowledging ticket");
                        release(&unack_ticket);
                        Some(ResolvedAcknowledgement::RelayingLoss(*channel.get_id()))
                    }
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hopr_api::types::{crypto_random::Randomizable, primitive::prelude::HoprBalance};

    use super::*;
    use crate::utils::*;

    #[cfg(feature = "serde")]
    #[test]
    fn max_expired_unacked_value_round_trips_through_yaml() -> anyhow::Result<()> {
        let cfg: HoprUnacknowledgedTicketProcessorConfig =
            serde_saphyr::from_str("max_expired_unacked_value: 3 wxHOPR\n")?;
        assert_eq!(
            HoprBalance::new_base(3),
            cfg.max_expired_unacked_value,
            "a configured bad-debt limit must be read from the config"
        );
        let serialized = serde_saphyr::to_string(&cfg)?;
        let reparsed: HoprUnacknowledgedTicketProcessorConfig = serde_saphyr::from_str(&serialized)?;
        assert_eq!(cfg, reparsed);

        let omitted: HoprUnacknowledgedTicketProcessorConfig = serde_saphyr::from_str("{}\n")?;
        assert_eq!(
            crate::unacked_value_ledger::default_max_expired_unacked(),
            omitted.max_expired_unacked_value,
            "an omitted limit must fall back to the default"
        );
        Ok(())
    }

    /// Builds an unacknowledged ticket on the `PEERS[0] -> PEERS[1]` channel with the given
    /// `index` and `channel_epoch`, solved by the given `ack_share`.
    fn build_unack_ticket(index: u64, channel_epoch: u32, ack_share: &HalfKey) -> anyhow::Result<UnacknowledgedTicket> {
        build_unack_ticket_from(&PEERS[0].0, &PEERS[1].0, index, channel_epoch, ack_share)
    }

    /// Same as [`build_unack_ticket`], but signed by `issuer` with the ticket's counterparty field set to
    /// `counterparty`.
    fn build_unack_ticket_from(
        issuer: &ChainKeypair,
        counterparty: &ChainKeypair,
        index: u64,
        channel_epoch: u32,
        ack_share: &HalfKey,
    ) -> anyhow::Result<UnacknowledgedTicket> {
        let own_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, ack_share)?;

        Ok(TicketBuilder::default()
            .counterparty(counterparty)
            .index(index)
            .channel_epoch(channel_epoch)
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(issuer, &Hash::default())?
            .into_unacknowledged(own_share))
    }

    #[parameterized::parameterized(batch = { true, false })]
    #[parameterized_macro(tokio::test)]
    async fn ticket_processor_should_acknowledge_previously_inserted_tickets(batch: bool) -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;

        let node = create_node(1, &blokli_client).await?;

        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig {
                use_batch_verification: batch,
                ..HoprUnacknowledgedTicketProcessorConfig::default()
            },
        );

        const NUM_TICKETS: usize = 5;

        let mut acks = Vec::with_capacity(5);
        for index in 0..NUM_TICKETS {
            let own_share = HalfKey::random();
            let ack_share = HalfKey::random();
            let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

            let unack_ticket = TicketBuilder::default()
                .counterparty(&PEERS[1].0)
                .index(index as u64)
                .channel_epoch(1)
                .amount(10_u32)
                .challenge(challenge)
                .build_signed(&PEERS[0].0, &Hash::default())?
                .into_unacknowledged(own_share);

            ticket_processor.insert_unacknowledged_ticket(
                PEERS[2].1.public(),
                ack_share.to_challenge()?,
                unack_ticket,
            )?;

            acks.push(VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak());
        }

        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), acks)?;
        assert_eq!(NUM_TICKETS, resolutions.len());
        assert!(
            resolutions
                .iter()
                .all(|res| matches!(res, ResolvedAcknowledgement::RelayingWin(_)))
        );

        Ok(())
    }

    #[tokio::test]
    async fn a_loss_releases_its_reservation_but_a_win_keeps_it_until_the_ttl() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );
        let ledger = ticket_processor.unacked_value_ledger();
        let issuer = PEERS[0].0.public().to_address();

        let mut acks = Vec::new();
        for (index, win_prob) in [(0u64, WinningProbability::NEVER), (1, WinningProbability::ALWAYS)] {
            let own_share = HalfKey::random();
            let ack_share = HalfKey::random();
            let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;
            let ticket = TicketBuilder::default()
                .counterparty(&PEERS[1].0)
                .index(index)
                .win_prob(win_prob)
                .channel_epoch(1)
                .amount(10_u32)
                .challenge(challenge)
                .build_signed(&PEERS[0].0, &Hash::default())?
                .into_unacknowledged(own_share);
            let amount = ticket.verified_ticket().amount;
            ledger
                .try_reserve(
                    &issuer,
                    1,
                    index,
                    amount,
                    amount,
                    HoprBalance::new_base(100),
                    HoprBalance::zero(),
                )
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, ticket)?;
            acks.push(VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak());
        }
        assert_eq!(HoprBalance::from(20_u32), ledger.reserved(&issuer));

        assert_eq!(
            2,
            ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), acks)?.len()
        );
        // Only the win's reservation remains
        assert_eq!(HoprBalance::from(10_u32), ledger.reserved(&issuer));

        Ok(())
    }

    #[tokio::test]
    async fn acknowledged_loss_and_handed_over_win_create_no_bad_debt() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ledger = std::sync::Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
            std::time::Duration::from_millis(50),
            HoprBalance::from(5_u32),
        ));
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        )
        .with_unacked_value_ledger(ledger.clone());
        let issuer = PEERS[0].0.public().to_address();
        let amount = HoprBalance::from(10_u32);

        // A losing ticket: its reservation is released by the acknowledgement.
        let loss_ack_share = HalfKey::random();
        let loss_own_share = HalfKey::random();
        let loss_challenge = Challenge::from_own_share_and_half_key(&loss_own_share.to_challenge()?, &loss_ack_share)?;
        let loss_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .win_prob(WinningProbability::NEVER)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(loss_challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(loss_own_share);
        ledger
            .try_reserve(
                &issuer,
                1,
                0,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ticket_processor.insert_unacknowledged_ticket(
            PEERS[2].1.public(),
            loss_ack_share.to_challenge()?,
            loss_ticket,
        )?;
        let resolved = ticket_processor.acknowledge_tickets(
            *PEERS[2].1.public(),
            vec![VerifiedAcknowledgement::new(loss_ack_share, &PEERS[2].1).leak()],
        )?;
        assert!(matches!(
            resolved.as_slice(),
            [ResolvedAcknowledgement::RelayingLoss(_)]
        ));

        // A winning ticket: its reservation is released by the hand-over to the ticket manager.
        let win_ack_share = HalfKey::random();
        let win_ticket = build_unack_ticket(1, 1, &win_ack_share)?;
        ledger
            .try_reserve(
                &issuer,
                1,
                1,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ticket_processor.insert_unacknowledged_ticket(
            PEERS[2].1.public(),
            win_ack_share.to_challenge()?,
            win_ticket,
        )?;
        let resolved = ticket_processor.acknowledge_tickets(
            *PEERS[2].1.public(),
            vec![VerifiedAcknowledgement::new(win_ack_share, &PEERS[2].1).leak()],
        )?;
        assert!(matches!(resolved.as_slice(), [ResolvedAcknowledgement::RelayingWin(_)]));
        ledger.hand_over(&issuer, 1, 1, win_ticket.verified_ticket().amount);

        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        assert_eq!(
            HoprBalance::zero(),
            ledger.expired_unacked(&issuer),
            "acknowledged loss and handed-over win must not turn into bad debt"
        );
        assert_eq!(amount, ledger.handoff_mark(&issuer));
        Ok(())
    }

    #[tokio::test]
    async fn late_acknowledgement_after_ledger_ttl_reverses_bad_debt() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        // Short ledger TTL, long processor cache TTL: the ledger prunes a reservation before the
        // acknowledgement resolves, as when the cache and ledger clocks differ or resolution crosses the TTL.
        let ledger = std::sync::Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
            std::time::Duration::from_millis(50),
            HoprBalance::from(100_u32),
        ));
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        )
        .with_unacked_value_ledger(ledger.clone());
        let issuer = PEERS[0].0.public().to_address();
        let amount = HoprBalance::from(10_u32);

        let loss_ack_share = HalfKey::random();
        let loss_own_share = HalfKey::random();
        let loss_challenge = Challenge::from_own_share_and_half_key(&loss_own_share.to_challenge()?, &loss_ack_share)?;
        let loss_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .win_prob(WinningProbability::NEVER)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(loss_challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(loss_own_share);
        ledger
            .try_reserve(
                &issuer,
                1,
                0,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ticket_processor.insert_unacknowledged_ticket(
            PEERS[2].1.public(),
            loss_ack_share.to_challenge()?,
            loss_ticket,
        )?;

        let win_ack_share = HalfKey::random();
        let win_ticket = build_unack_ticket(1, 1, &win_ack_share)?;
        ledger
            .try_reserve(
                &issuer,
                1,
                1,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ticket_processor.insert_unacknowledged_ticket(
            PEERS[2].1.public(),
            win_ack_share.to_challenge()?,
            win_ticket,
        )?;

        std::thread::sleep(std::time::Duration::from_millis(80));
        // Another ledger access prunes both expired reservations into bad debt before the acks resolve.
        assert_eq!(HoprBalance::from(20_u32), ledger.expired_unacked(&issuer));

        let resolved = ticket_processor.acknowledge_tickets(
            *PEERS[2].1.public(),
            vec![
                VerifiedAcknowledgement::new(loss_ack_share, &PEERS[2].1).leak(),
                VerifiedAcknowledgement::new(win_ack_share, &PEERS[2].1).leak(),
            ],
        )?;
        assert!(
            resolved
                .iter()
                .any(|resolution| matches!(resolution, ResolvedAcknowledgement::RelayingLoss(_)))
        );
        assert!(
            resolved
                .iter()
                .any(|resolution| matches!(resolution, ResolvedAcknowledgement::RelayingWin(_)))
        );

        // Both late settlements reverse only their own debt: the loss is released, the win stays reserved.
        assert_eq!(HoprBalance::zero(), ledger.expired_unacked(&issuer));
        assert_eq!(amount, ledger.reserved(&issuer));

        ledger.hand_over(&issuer, 1, 1, win_ticket.verified_ticket().amount);
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        assert_eq!(amount, ledger.handoff_mark(&issuer));
        Ok(())
    }

    #[tokio::test]
    async fn dropping_an_unforwarded_ticket_releases_its_reservation_and_cache_entry() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig {
                unack_ticket_timeout: std::time::Duration::from_millis(50),
                ..HoprUnacknowledgedTicketProcessorConfig::default()
            },
        );
        let ledger = ticket_processor.unacked_value_ledger();
        let issuer = PEERS[0].0.public().to_address();
        let ack_share = HalfKey::random();
        let challenge = ack_share.to_challenge()?;
        let ticket = build_unack_ticket(0, 1, &ack_share)?;
        let amount = ticket.verified_ticket().amount;

        ledger
            .try_reserve(
                &issuer,
                1,
                0,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), challenge, ticket)?;
        assert_eq!(amount, ledger.reserved(&issuer));
        let awaiting = ticket_processor
            .unacknowledged_tickets
            .get(PEERS[2].1.public())
            .context("the next hop should have an unacknowledged-ticket cache")?;
        assert!(awaiting.contains_key(&challenge));

        ticket_processor.drop_unforwarded_ticket(PEERS[2].1.public(), challenge, &ticket);

        assert_eq!(
            HoprBalance::zero(),
            ledger.reserved(&issuer),
            "dropping the unforwarded ticket must release its reservation immediately"
        );
        awaiting.run_pending_tasks();
        assert!(
            !awaiting.contains_key(&challenge),
            "dropping the unforwarded ticket must remove it from the acknowledgement cache"
        );
        assert_eq!(0, awaiting.entry_count());

        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(
            HoprBalance::zero(),
            ledger.expired_unacked(&issuer),
            "a dropped unforwarded ticket must not expire into the issuer's bad debt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn acknowledgement_releases_the_shared_outgoing_ticket_exposure() -> anyhow::Result<()> {
        use std::num::NonZeroU8;

        use hopr_ticket_manager::{HoprTicketFactory, MemoryStore};

        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let outgoing_ledger = std::sync::Arc::new(crate::OutgoingTicketLedger::new());
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        )
        .with_outgoing_ticket_ledger(outgoing_ledger.clone());
        let ack_share = HalfKey::random();
        let challenge = ack_share.to_challenge()?;

        let outgoing_channel = ChannelEntry::builder()
            .between(&PEERS[1].0, &PEERS[2].0)
            .balance(HoprBalance::new_base(100))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        outgoing_ledger
            .new_multihop_ticket(
                &HoprTicketFactory::new(MemoryStore::default()),
                &outgoing_channel,
                NonZeroU8::new(2).expect("path position"),
                WinningProbability::ALWAYS,
                HoprBalance::new_base(1),
                Some((*PEERS[2].1.public(), challenge)),
            )
            .map_err(|e| anyhow::anyhow!("outgoing ticket: {e}"))?;
        assert!(outgoing_ledger.total_outstanding() > HoprBalance::zero());

        let ticket = build_unack_ticket(0, 1, &ack_share)?;
        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), challenge, ticket)?;
        let resolved = ticket_processor.acknowledge_tickets(
            *PEERS[2].1.public(),
            vec![VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak()],
        )?;
        assert_eq!(1, resolved.len());
        assert_eq!(
            HoprBalance::zero(),
            outgoing_ledger.total_outstanding(),
            "the acknowledgement must release the outgoing ticket exposure"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_reject_acknowledgements_from_unexpected_sender() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;

        let node = create_node(1, &blokli_client).await?;

        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        const NUM_ACKS: usize = 5;

        let mut acks = Vec::with_capacity(5);
        for _ in 0..NUM_ACKS {
            let ack_share = HalfKey::random();
            acks.push(VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak());
        }

        assert!(matches!(
            ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), acks),
            Err(TicketAcknowledgementError::UnexpectedAcknowledgement)
        ));

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_ignore_bogus_acknowledgements() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

        let unack_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(own_share);

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, unack_ticket)?;

        // Create an acknowledgement from a DIFFERENT peer, but we'll try to pass it as if it's from PEERS[2]
        let bogus_ack_share = HalfKey::random();
        let bogus_ack = VerifiedAcknowledgement::new(bogus_ack_share, &PEERS[1].1).leak();

        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), vec![bogus_ack])?;
        // Should ignore because signature is invalid (it's from PEERS[1] but we're telling the processor it's from
        // PEERS[2])
        assert_eq!(0, resolutions.len());

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_ignore_unknown_challenges() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        // We insert ONE ticket
        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

        let unack_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(own_share);

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, unack_ticket)?;

        // Now we send TWO acks: one for the ticket we inserted, and one random/unknown
        let unknown_ack_share = HalfKey::random();
        let acks = vec![
            VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak(),
            VerifiedAcknowledgement::new(unknown_ack_share, &PEERS[2].1).leak(),
        ];

        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), acks)?;
        // Should only resolve the one we knew about
        assert_eq!(1, resolutions.len());

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_ignore_epoch_mismatch() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

        // Channel in utils.rs has epoch 1. We'll create a ticket with epoch 2.
        let unack_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .channel_epoch(2) // Mismatch!
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(own_share);

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, unack_ticket)?;

        let ack = VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak();
        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), vec![ack])?;
        assert_eq!(0, resolutions.len());

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_ignore_missing_channel() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

        let unknown_issuer = ChainKeypair::random();

        let unack_ticket = TicketBuilder::default()
            .counterparty(&node.chain_key)
            .index(0)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(&unknown_issuer, &Hash::default())?
            .into_unacknowledged(own_share);

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, unack_ticket)?;

        let ack = VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak();
        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), vec![ack])?;
        assert_eq!(
            0,
            resolutions.len(),
            "Expected 0 resolutions for missing channel, got: {:?}",
            resolutions
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_handle_losing_tickets() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );

        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;

        let unack_ticket = TicketBuilder::default()
            .counterparty(&PEERS[1].0)
            .index(0)
            .win_prob(WinningProbability::NEVER)
            .channel_epoch(1)
            .amount(0_u32)
            .challenge(challenge)
            .build_signed(&PEERS[0].0, &Hash::default())?
            .into_unacknowledged(own_share);

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), ack_share.to_challenge()?, unack_ticket)?;

        let ack = VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak();
        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), vec![ack])?;
        assert_eq!(1, resolutions.len());
        assert!(
            matches!(resolutions[0], ResolvedAcknowledgement::RelayingLoss(_)),
            "Expected RelayingLoss for 0-amount ticket, got: {:?}",
            resolutions[0]
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_processor_should_reject_duplicate_acknowledgement_challenge() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        );
        let ledger = ticket_processor.unacked_value_ledger();
        let issuer = PEERS[0].0.public().to_address();
        let amount = HoprBalance::from(10_u32);

        // Two tickets on distinct indices and with distinct ticket challenges, but sharing the
        // acknowledgement challenge (the cache key used by `acknowledge_tickets`).
        let ack_share = HalfKey::random();
        let challenge = ack_share.to_challenge()?;
        let first_ticket = build_unack_ticket(1, 1, &ack_share).context("should build first ticket")?;
        let second_ticket = build_unack_ticket(2, 1, &ack_share).context("should build second ticket")?;

        ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), challenge, first_ticket)?;

        // The decoder reserved the second ticket's key before handing it to the processor.
        ledger
            .try_reserve(
                &issuer,
                1,
                2,
                amount,
                amount,
                HoprBalance::new_base(100),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;

        let result = ticket_processor.insert_unacknowledged_ticket(PEERS[2].1.public(), challenge, second_ticket);
        assert!(
            matches!(result, Err(HoprProtocolError::InvalidState(_))),
            "expected duplicate acknowledgement challenge to be rejected, got: {:?}",
            result
        );
        assert_eq!(
            HoprBalance::zero(),
            ledger.reserved(&issuer),
            "the rejected duplicate must release its ledger reservation"
        );

        // The rejected ticket's index stays used, so the decoder refuses a retry on it; the issuer's
        // next index with a fresh acknowledgement challenge is accepted.
        assert!(
            matches!(
                ledger.try_reserve(
                    &issuer,
                    1,
                    2,
                    amount,
                    amount,
                    HoprBalance::new_base(100),
                    HoprBalance::zero(),
                ),
                Err(crate::unacked_value_ledger::ReserveError::IndexUsed)
            ),
            "the rejected ticket's index must stay used"
        );
        let retry_ack_share = HalfKey::random();
        let retry_ticket = build_unack_ticket(3, 1, &retry_ack_share).context("should build retry ticket")?;
        ticket_processor.insert_unacknowledged_ticket(
            PEERS[2].1.public(),
            retry_ack_share.to_challenge()?,
            retry_ticket,
        )?;

        // The incumbent ticket must remain intact and both accepted tickets must be acknowledged.
        let awaiting = ticket_processor
            .unacknowledged_tickets
            .get(PEERS[2].1.public())
            .context("the next hop should have an unacknowledged-ticket cache")?;
        let incumbent = awaiting
            .get(&challenge)
            .context("the incumbent ticket must remain in the cache")?;
        assert_eq!(1, incumbent.verified_ticket().index);

        let acks = vec![
            VerifiedAcknowledgement::new(ack_share, &PEERS[2].1).leak(),
            VerifiedAcknowledgement::new(retry_ack_share, &PEERS[2].1).leak(),
        ];
        let resolutions = ticket_processor.acknowledge_tickets(*PEERS[2].1.public(), acks)?;
        assert_eq!(2, resolutions.len());
        assert!(
            resolutions
                .iter()
                .all(|resolution| matches!(resolution, ResolvedAcknowledgement::RelayingWin(_))),
            "expected the accepted tickets to be redeemable, got: {:?}",
            resolutions
        );

        Ok(())
    }

    /// Per-next-hop capacity used by the test below. It equals the minimum accepted by the config validator.
    const SMALL_CACHE_CAPACITY: usize = 100;

    /// At capacity, a next hop's unacknowledged-ticket cache must discard its oldest tickets and keep
    /// the newest, which are the ones still likely to be acknowledged.
    #[tokio::test]
    async fn ticket_processor_should_discard_the_oldest_unacknowledged_tickets_at_capacity() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let node = create_node(1, &blokli_client).await?;
        let ticket_processor = HoprUnacknowledgedTicketProcessor::new(
            node.chain_api.clone(),
            node.chain_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig {
                max_unack_tickets: SMALL_CACHE_CAPACITY,
                ..HoprUnacknowledgedTicketProcessorConfig::default()
            },
        );

        let mut challenges = Vec::with_capacity(5 * SMALL_CACHE_CAPACITY);
        for index in 0..(5 * SMALL_CACHE_CAPACITY) as u64 {
            let ack_share = HalfKey::random();
            let ticket = build_unack_ticket(index, 1, &ack_share)
                .with_context(|| format!("should build ticket with index {index}"))?;
            let challenge = ack_share.to_challenge().context("should derive challenge")?;
            ticket_processor
                .insert_unacknowledged_ticket(PEERS[2].1.public(), challenge, ticket)
                .with_context(|| format!("ticket with index {index} must be accepted"))?;
            challenges.push(challenge);
        }

        let awaiting_ack = ticket_processor
            .unacknowledged_tickets
            .get(PEERS[2].1.public())
            .context("the next hop should have an unacknowledged-ticket cache")?;
        awaiting_ack.run_pending_tasks();

        let (oldest, newest) = (
            challenges.first().context("should have the oldest challenge")?,
            challenges.last().context("should have the newest challenge")?,
        );
        assert!(
            awaiting_ack.contains_key(newest),
            "the newest unacknowledged ticket must be kept at capacity"
        );
        assert!(
            !awaiting_ack.contains_key(oldest),
            "the oldest unacknowledged ticket must be discarded at capacity"
        );
        assert!(
            awaiting_ack.entry_count() <= SMALL_CACHE_CAPACITY as u64,
            "the cache must stay bounded by max_unack_tickets"
        );

        Ok(())
    }
}
