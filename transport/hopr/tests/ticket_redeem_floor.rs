//! Regression test: winning tickets whose face value is below the node's redemption floor
//! must be rejected even when their expected value matches the minimum ticket price.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use futures::{FutureExt, StreamExt, future::BoxFuture};
use hopr_api::{
    chain::{ChainReceipt, ChainWriteTicketOperations, TicketRedeemError},
    tickets::{RedemptionResult, TicketFactory, TicketManagement},
    types::{crypto::prelude::*, crypto_random::Randomizable, internal::prelude::*, primitive::prelude::*},
};
use hopr_crypto_packet::{errors::ValidationErrorKind, prelude::validate_unacknowledged_ticket};
use hopr_ticket_manager::{HoprTicketManager, MemoryStore};

const TICKETS: u64 = 10;

#[derive(Clone, Default)]
struct AcceptingChain(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl ChainWriteTicketOperations for AcceptingChain {
    type Error = std::io::Error;

    async fn redeem_ticket<'a>(
        &'a self,
        ticket: RedeemableTicket,
    ) -> Result<
        BoxFuture<'a, Result<(VerifiedTicket, ChainReceipt), TicketRedeemError<Self::Error>>>,
        TicketRedeemError<Self::Error>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(async move { Ok((ticket.ticket, ChainReceipt::default())) }.boxed())
    }
}

fn channel_entry(issuer: &ChainKeypair, relay: &ChainKeypair) -> ChannelEntry {
    ChannelEntry::builder()
        .source(issuer)
        .destination(relay)
        .balance("100 wxHOPR".parse().expect("valid balance"))
        .ticket_index(0)
        .status(ChannelStatus::Open)
        .epoch(1)
        .build()
        .expect("valid channel")
}

fn build_ticket(
    issuer: &ChainKeypair,
    relay: &ChainKeypair,
    index: u64,
    face: HoprBalance,
) -> anyhow::Result<(Ticket, HalfKey, HalfKey)> {
    let (own_share, ack_share) = (HalfKey::random(), HalfKey::random());
    let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;
    let ticket = TicketBuilder::default()
        .counterparty(relay)
        .index(index)
        .win_prob(WinningProbability::ALWAYS)
        .channel_epoch(1)
        .balance(face)
        .challenge(challenge)
        .build_signed(issuer, &Hash::default())?
        .leak();
    Ok((ticket, own_share, ack_share))
}

#[test]
fn winning_tickets_below_redemption_floor_are_rejected() -> anyhow::Result<()> {
    let (issuer, relay) = (ChainKeypair::random(), ChainKeypair::random());
    let channel = channel_entry(&issuer, &relay);
    let required_win_prob: WinningProbability = 0.01f64.try_into()?;
    let floor: HoprBalance = "1 wxHOPR".parse()?;

    for face in ["0.002 wxHOPR", "0.999999 wxHOPR"] {
        let face: HoprBalance = face.parse()?;
        for index in 0..TICKETS {
            let (ticket, _, _) = build_ticket(&issuer, &relay, index, face)?;
            validate_unacknowledged_ticket(
                ticket,
                &channel,
                face,
                HoprBalance::zero(),
                required_win_prob,
                2,
                channel.balance,
                &Hash::default(),
                std::time::SystemTime::now(),
            )
            .map_err(|e| anyhow::anyhow!("expected-value-only validation must accept: {:?}", e.kind))?;

            let (ticket, _, _) = build_ticket(&issuer, &relay, index, face)?;
            let error = validate_unacknowledged_ticket(
                ticket,
                &channel,
                face,
                floor,
                required_win_prob,
                2,
                channel.balance,
                &Hash::default(),
                std::time::SystemTime::now(),
            )
            .expect_err("ticket below the redemption floor must be rejected");
            assert!(
                matches!(error.kind, ValidationErrorKind::LowValue(value) if value == floor),
                "expected LowValue({floor}), got: {:?}",
                error.kind
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn winning_tickets_at_redemption_floor_are_redeemed() -> anyhow::Result<()> {
    let face: HoprBalance = "1 wxHOPR".parse()?;
    let floor = face;
    let required_win_prob: WinningProbability = 0.01f64.try_into()?;
    let (issuer, relay) = (ChainKeypair::random(), ChainKeypair::random());
    let channel = channel_entry(&issuer, &relay);
    let (manager, factory) = HoprTicketManager::new_with_factory(MemoryStore::default());

    let mut accepted_value = HoprBalance::zero();
    for index in 0..TICKETS {
        let (ticket, own_share, ack_share) = build_ticket(&issuer, &relay, index, face)?;
        let verified = validate_unacknowledged_ticket(
            ticket,
            &channel,
            face,
            floor,
            required_win_prob,
            2,
            factory.remaining_incoming_channel_stake(&channel)?,
            &Hash::default(),
            std::time::SystemTime::now(),
        )
        .map_err(|e| anyhow::anyhow!("ticket at the redemption floor was rejected: {:?}", e.kind))?;
        accepted_value += face;

        let winning = verified
            .into_unacknowledged(own_share)
            .acknowledge(&ack_share)?
            .into_redeemable(&relay, &Hash::default())?;
        manager.insert_incoming_ticket(winning)?;
    }

    let chain = AcceptingChain::default();
    let mut redeemed = 0usize;
    let mut redeemed_value = HoprBalance::zero();
    let mut neglected = 0usize;
    {
        let stream = manager.redeem_stream(chain.clone(), *channel.get_id(), Some(floor))?;
        futures::pin_mut!(stream);
        while let Some(result) = stream.next().await {
            match result? {
                RedemptionResult::Redeemed(ticket) => {
                    redeemed += 1;
                    redeemed_value += ticket.verified_ticket().amount;
                }
                RedemptionResult::ValueTooLow(_) => neglected += 1,
                RedemptionResult::RejectedOnChain(..) => anyhow::bail!("mock chain rejected a ticket"),
            }
        }
    }

    assert_eq!(TICKETS as usize, redeemed);
    assert_eq!(0, neglected);
    assert_eq!(accepted_value, redeemed_value);
    assert_eq!(TICKETS as usize, chain.0.load(Ordering::SeqCst));
    Ok(())
}
