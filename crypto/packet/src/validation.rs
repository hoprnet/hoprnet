use std::time::SystemTime;

use hopr_types::{crypto::types::Hash, internal::prelude::*, primitive::prelude::*};
use tracing::{debug, instrument};

use crate::errors::{TicketValidationError, ValidationErrorKind};

/// Minimum face value accepted for `min_ticket_amount` over `path_pos` hops: the smaller of
/// the exact expected-value threshold and the ticket factory's floor-rounded price.
fn min_face_value(min_ticket_amount: HoprBalance, win_prob: WinningProbability, path_pos: u8) -> HoprBalance {
    if min_ticket_amount.is_zero() {
        return HoprBalance::zero();
    }

    // `(as_luck() + 1) >> 4` is the 52-bit mantissa of the probability.
    let mantissa = U256::from((win_prob.as_luck() + 1) >> 4);
    if mantissa.is_zero() {
        return HoprBalance::from(U256::max_value());
    }

    let scale = U256::from(1u64 << 52);
    let hops = U256::from(path_pos.max(1) as u64);
    let total = min_ticket_amount.amount();

    // Exact expected-value threshold, and the floor-rounded face value produced by the ticket factory.
    let exact = total.saturating_mul(scale).saturating_add(mantissa - U256::from(1u64)) / mantissa;
    let per_hop = total.saturating_add(hops - U256::from(1u64)) / hops;
    let factory = (per_hop.saturating_mul(scale) / mantissa).saturating_mul(hops);

    HoprBalance::from(exact.min(factory))
}

/// Performs validations of the given unacknowledged ticket and channel.
/// This is a higher-level function, hence it is not in `hopr-internal-types` crate.
/// `path_pos` is this node's 1-based path position, i.e. the number of hops `min_ticket_amount` covers;
/// values below 1 are treated as 1.
/// `min_incoming_ticket_value` is the minimum face value required when the winning probability exceeds
/// `required_win_prob`; a ticket at the required minimum is accepted at its expected value. Zero disables the floor.
/// `now` is the current time used to reject pending-to-close channels whose closure time has passed.
#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace", skip_all, err)]
pub fn validate_unacknowledged_ticket(
    ticket: Ticket,
    channel: &ChannelEntry,
    min_ticket_amount: HoprBalance,
    min_incoming_ticket_value: HoprBalance,
    required_win_prob: WinningProbability,
    path_pos: u8,
    unrealized_balance: HoprBalance,
    domain_separator: &Hash,
    now: SystemTime,
) -> Result<VerifiedTicket, TicketValidationError> {
    debug!(source = %channel.source, %ticket, "validating unacknowledged ticket");

    // The ticket signer MUST be the sender
    let verified_ticket = ticket
        .verify(&channel.source, domain_separator)
        .map_err(|ticket| TicketValidationError {
            kind: ValidationErrorKind::InvalidSigner,
            ticket,
            issuer: None,
        })?;

    let inner_ticket = verified_ticket.verified_ticket();

    // The ticket face value MUST meet the minimum acceptable for min_ticket_amount at its winning
    // probability. A ticket whose winning probability exceeds the network minimum must also reach
    // the minimum face value the node is willing to redeem; the network-minimum winner is the honest
    // default and is not raised to that floor.
    let mut min_face_value = min_face_value(min_ticket_amount, verified_ticket.win_prob(), path_pos);
    if verified_ticket.win_prob().approx_cmp(&required_win_prob).is_gt() {
        min_face_value = min_face_value.max(min_incoming_ticket_value);
    }
    if inner_ticket.amount.lt(&min_face_value) {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::LowValue(min_face_value),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // The ticket must have at least the required winning probability
    if verified_ticket.win_prob().approx_cmp(&required_win_prob).is_lt() {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::LowWinProb(required_win_prob),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // The channel MUST be open or pending to close with an unexpired closure time
    if channel.status == ChannelStatus::Closed {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::ChannelClosed(*channel.get_id()),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    if let ChannelStatus::PendingToClose(closure_time) = channel.status
        && channel.closure_time_passed(now)
    {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::ChannelClosureTimePassed(*channel.get_id(), closure_time),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // The ticket's channelEpoch MUST match the current channel's epoch
    if channel.channel_epoch != inner_ticket.channel_epoch {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::EpochMismatch(channel.channel_epoch),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // The ticket counterparty MUST be the channel's destination, otherwise the
    // ticket is unredeemable by construction (its channel id would not match
    // any real channel) yet it would still be accepted and relayed here.
    if inner_ticket.counterparty != channel.destination {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::WrongCounterparty(channel.destination),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // The ticket's index MUST be greater or equal than the channel's ticketIndex
    if inner_ticket.index < channel.ticket_index {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::IndexTooLow(channel.ticket_index),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    // Ensure that the sender has enough funds
    debug!(%unrealized_balance, channel_id = %channel.get_id(), "checking if sender has enough funds");
    if inner_ticket.amount.gt(&unrealized_balance) {
        return Err(TicketValidationError {
            kind: ValidationErrorKind::InsufficientFunds(*channel.get_id(), unrealized_balance),
            ticket: (*inner_ticket).into(),
            issuer: Some(*verified_ticket.verified_issuer()),
        });
    }

    Ok(verified_ticket)
}

#[cfg(test)]
mod tests {
    use std::{ops::Add, time::Duration};

    use anyhow::Context;
    use hex_literal::hex;
    use hopr_types::crypto::prelude::*;
    use lazy_static::lazy_static;

    use super::*;
    use crate::validation::validate_unacknowledged_ticket;

    const SENDER_PRIV_BYTES: [u8; 32] = hex!("492057cf93e99b31d2a85bc5e98a9c3aa0021feec52c227cc8170e8f7d047775");
    const TARGET_PRIV_BYTES: [u8; 32] = hex!("5bf21ea8cccd69aa784346b07bf79c84dac606e00eecaa68bf8c31aff397b1ca");

    lazy_static! {
        static ref SENDER_PRIV_KEY: ChainKeypair =
            ChainKeypair::from_secret(&SENDER_PRIV_BYTES).expect("lazy static keypair should be valid");
        static ref TARGET_PRIV_KEY: ChainKeypair =
            ChainKeypair::from_secret(&TARGET_PRIV_BYTES).expect("lazy static keypair should be valid");
    }

    fn create_valid_ticket() -> anyhow::Result<Ticket> {
        Ok(TicketBuilder::default()
            .counterparty(&*TARGET_PRIV_KEY)
            .amount(1)
            .index(1)
            .win_prob(1.0.try_into()?)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())?
            .leak())
    }

    fn create_channel_entry() -> ChannelEntry {
        ChannelEntry::builder()
            .between(&*SENDER_PRIV_KEY, &*TARGET_PRIV_KEY)
            .amount(100)
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn test_ticket_validation_should_pass_if_ticket_ok() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let channel = create_channel_entry();

        let more_than_ticket_balance = ticket.amount.add(500);

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            more_than_ticket_balance,
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_ok());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_should_fail_if_signer_not_sender() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0f64.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_should_fail_if_ticket_amount_is_low() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            2.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_should_fail_if_ticket_chance_is_low() -> anyhow::Result<()> {
        let mut ticket = create_valid_ticket()?;
        ticket.encoded_win_prob = WinningProbability::try_from(0.5f64)?.into();
        let ticket = *ticket.sign(&SENDER_PRIV_KEY, &Hash::default()).verified_ticket();

        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_should_fail_if_channel_is_closed() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let mut channel = create_channel_entry();
        channel.status = ChannelStatus::Closed;

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        let error = ret.expect_err("ticket on closed channel must be rejected");
        assert!(
            matches!(error.kind, ValidationErrorKind::ChannelClosed(_)),
            "expected ChannelClosed, got: {:?}",
            error.kind
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_pass_if_channel_pending_to_close_before_closure() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut channel = create_channel_entry();
        channel.status = ChannelStatus::PendingToClose(now + Duration::from_secs(60));

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0f64.try_into().context("should convert required win prob")?,
            1,
            100.into(),
            &Hash::default(),
            now,
        );

        assert!(
            ret.is_ok(),
            "ticket on pending-to-close channel before closure must be accepted, got: {ret:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_fail_if_channel_closure_time_passed() -> anyhow::Result<()> {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

        for closure_time in [now - Duration::from_secs(1), now] {
            let ticket = create_valid_ticket()?;
            let mut channel = create_channel_entry();
            channel.status = ChannelStatus::PendingToClose(closure_time);
            let expected_id = *channel.get_id();

            let ret = validate_unacknowledged_ticket(
                ticket,
                &channel,
                1.into(),
                HoprBalance::zero(),
                1.0f64.try_into().context("should convert required win prob")?,
                1,
                100.into(),
                &Hash::default(),
                now,
            );

            let error = ret.expect_err("ticket on pending-to-close channel with elapsed closure time must be rejected");
            assert!(
                matches!(
                    error.kind,
                    ValidationErrorKind::ChannelClosureTimePassed(id, time)
                        if id == expected_id && time == closure_time
                ),
                "expected ChannelClosureTimePassed, got: {:?}",
                error.kind
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_should_fail_if_ticket_epoch_does_not_match_2() -> anyhow::Result<()> {
        let mut ticket = create_valid_ticket()?;
        ticket.channel_epoch = 2u32;
        let ticket = *ticket.sign(&SENDER_PRIV_KEY, &Hash::default()).verified_ticket();

        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_fail_if_does_not_have_funds() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let mut channel = create_channel_entry();
        channel.balance = 0.into();
        channel.channel_epoch = ticket.channel_epoch;

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_ticket_validation_fail_when_index_is_lower_than_channel_index() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let mut channel = create_channel_entry();
        channel.ticket_index = 2;
        channel.channel_epoch = ticket.channel_epoch;

        assert!(ticket.index < channel.ticket_index);

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            0.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_pass_when_index_equals_channel_index() -> anyhow::Result<()> {
        let ticket = create_valid_ticket()?;
        let mut channel = create_channel_entry();
        channel.ticket_index = ticket.index;
        channel.channel_epoch = ticket.channel_epoch;

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into()?,
            1,
            100.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(
            ret.is_ok(),
            "ticket with index == channel.ticket_index must be accepted, got: {:?}",
            ret
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_fail_if_counterparty_is_not_channel_destination() -> anyhow::Result<()> {
        let bogus_counterparty = ChainKeypair::random();
        let ticket = TicketBuilder::default()
            .counterparty(&bogus_counterparty)
            .amount(1)
            .index(1)
            .win_prob(1.0.try_into().context("should convert win prob")?)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())
            .context("should build signed ticket")?
            .leak();

        let channel = create_channel_entry();
        assert_ne!(ticket.counterparty, channel.destination);

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            1.into(),
            HoprBalance::zero(),
            1.0.try_into().context("should convert required win prob")?,
            1,
            100.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        let error = ret.expect_err("ticket with bogus counterparty must be rejected");
        assert!(
            matches!(error.kind, ValidationErrorKind::WrongCounterparty(_)),
            "expected WrongCounterparty, got: {:?}",
            error.kind
        );

        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_fail_if_expected_value_is_below_minimum() -> anyhow::Result<()> {
        let win_prob = WinningProbability::try_from_f64(0.5).context("should convert win prob")?;
        let ticket = TicketBuilder::default()
            .counterparty(&*TARGET_PRIV_KEY)
            .amount(3)
            .index(1)
            .win_prob(win_prob)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())
            .context("should build signed ticket")?
            .leak();
        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            3.into(),
            HoprBalance::zero(),
            win_prob,
            3,
            100.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        let error = ret.expect_err("ticket whose expected value is below the minimum must be rejected");
        assert!(
            matches!(error.kind, ValidationErrorKind::LowValue(value) if value == HoprBalance::from(6u64)),
            "expected LowValue(6), got: {:?}",
            error.kind
        );
        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_accept_floor_priced_multihop_ticket() -> anyhow::Result<()> {
        let path_pos = 3u8;
        let price_per_hop = HoprBalance::from(10u64);
        let min_ticket_amount = price_per_hop * U256::from(path_pos as u64);
        let win_prob = WinningProbability::try_from_f64(0.3).context("should convert win prob")?;
        let face = price_per_hop.div_f64(win_prob.into()).context("should price ticket")? * U256::from(path_pos as u64);
        let ticket = TicketBuilder::default()
            .counterparty(&*TARGET_PRIV_KEY)
            .balance(face)
            .index(1)
            .win_prob(win_prob)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())
            .context("should build signed ticket")?
            .leak();
        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            min_ticket_amount,
            HoprBalance::zero(),
            win_prob,
            path_pos,
            1000.into(),
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        assert!(ret.is_ok(), "floor-priced ticket must be accepted, got: {ret:?}");
        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_reject_ticket_below_redeemable_floor() -> anyhow::Result<()> {
        let face: HoprBalance = "0.002 wxHOPR".parse()?;
        let floor: HoprBalance = "1 wxHOPR".parse()?;
        let required_win_prob: WinningProbability = 0.01f64.try_into().context("should convert required win prob")?;
        let ticket = TicketBuilder::default()
            .counterparty(&*TARGET_PRIV_KEY)
            .balance(face)
            .index(1)
            .win_prob(WinningProbability::ALWAYS)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())
            .context("should build signed ticket")?
            .leak();
        let channel = create_channel_entry();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            face,
            floor,
            required_win_prob,
            2,
            face,
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );

        let error = ret.expect_err("winning ticket below the redemption floor must be rejected");
        assert!(
            matches!(error.kind, ValidationErrorKind::LowValue(value) if value == floor),
            "expected LowValue({floor}), got: {:?}",
            error.kind
        );

        let ret = validate_unacknowledged_ticket(
            ticket,
            &channel,
            face,
            face,
            required_win_prob,
            2,
            face,
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );
        assert!(
            ret.is_ok(),
            "ticket at the redemption floor must be accepted, got: {ret:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ticket_validation_should_accept_honest_minimum_winner_below_floor() -> anyhow::Result<()> {
        let required_win_prob: WinningProbability = 0.000125f64.try_into().context("valid win prob")?;
        let floor: HoprBalance = "1 wxHOPR".parse()?;
        let price_per_hop = HoprBalance::from(100u64);
        let face = HoprBalance::from(1_600_000u64);
        let ticket = TicketBuilder::default()
            .counterparty(&*TARGET_PRIV_KEY)
            .balance(face)
            .index(1)
            .win_prob(required_win_prob)
            .channel_epoch(1)
            .eth_challenge(Default::default())
            .build_signed(&SENDER_PRIV_KEY, &Hash::default())
            .context("should build signed ticket")?
            .leak();

        let ret = validate_unacknowledged_ticket(
            ticket,
            &create_channel_entry(),
            price_per_hop * U256::from(2u64),
            floor,
            required_win_prob,
            2,
            face,
            &Hash::default(),
            SystemTime::UNIX_EPOCH,
        );
        assert!(
            ret.is_ok(),
            "network-minimum winner must not be raised to the redemption floor, got: {ret:?}"
        );
        Ok(())
    }
}
