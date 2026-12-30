use std::{fmt::Debug, time::SystemTime};

use hopr_types::{
    crypto::{errors::CryptoError, prelude::SimplePseudonym},
    internal::{
        errors::CoreTypesError,
        prelude::{ChannelId, Ticket, WinningProbability},
    },
    primitive::{
        errors::GeneralError,
        prelude::{Address, HoprBalance},
    },
};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum PacketError {
    #[error("failed to decode packet: {0}")]
    PacketDecodingError(String),

    #[error("failed to construct packet: {0}")]
    PacketConstructionError(String),

    /// The packet was already seen, according to the caller's replay filter.
    ///
    /// Returned by [`HoprPacket::from_incoming_checked`](crate::packet::HoprPacket::from_incoming_checked) when
    /// the check found the tag already known, or when the commit that records new tags found it present - so the
    /// caller can assume the tag is recorded either way.
    #[error("packet replay detected")]
    PacketReplay,

    #[error("Proof of Relay challenge could not be verified")]
    PoRVerificationError,

    #[error("logic error during packet processing: {0}")]
    LogicError(String),

    #[error("underlying transport error while sending packet: {0}")]
    TransportError(String),

    #[error(transparent)]
    CryptographicError(#[from] CryptoError),

    #[error(transparent)]
    CoreTypesError(#[from] CoreTypesError),

    #[error(transparent)]
    SphinxError(#[from] crate::sphinx::errors::SphinxError),

    #[error(transparent)]
    PixError(#[from] hopr_protocol_pix::errors::PixError<SimplePseudonym>),

    #[error(transparent)]
    Other(#[from] GeneralError),
}

pub type Result<T> = std::result::Result<T, PacketError>;

/// Contains all possible validation errors that can occur during [ticket
/// validation](crate::validation::validate_unacknowledged_ticket).
#[derive(Debug, Clone, Copy, Error)]
pub enum ValidationErrorKind {
    /// Ticket signer does not match the sender.
    #[error("ticket signer does not match the sender")]
    InvalidSigner,
    /// Ticket amount is lower than the given minimum value.
    #[error("ticket amount is lower than {0}")]
    LowValue(HoprBalance),
    /// Ticket winning probability is lower than the given minimum value.
    #[error("ticket winning probability is lower than {0}")]
    LowWinProb(WinningProbability),
    /// The given channel is closed.
    #[error("channel {0} is closed")]
    ChannelClosed(ChannelId),
    /// The closure time of the pending-to-close channel has passed.
    #[error("channel {0} closure time {1:?} has passed")]
    ChannelClosureTimePassed(ChannelId, SystemTime),
    /// Ticket epoch does not match the given channel epoch.
    #[error("ticket epoch does not match channel epoch {0}")]
    EpochMismatch(u32),
    /// Ticket index is lower than the given channel ticket index.
    #[error("ticket index is lower than channel index {0}")]
    IndexTooLow(u64),
    /// Ticket counterparty does not match the channel destination.
    #[error("ticket counterparty does not match the channel destination {0}")]
    WrongCounterparty(Address),
    /// Not enough funds in the given channel to pay for the ticket.
    #[error("ticket value is greater than remaining unrealized balance {1} in channel {0}")]
    InsufficientFunds(ChannelId, HoprBalance),
}

impl ValidationErrorKind {
    /// Stable metric label of each variant, used as the value of the `type` label of the
    /// `hopr_packet_ticket_validation_errors` metric.
    ///
    /// This is the single source of truth for these names; adding a variant does not compile
    /// until its label has been decided here.
    pub const fn as_metric_label(&self) -> &'static str {
        match self {
            Self::InvalidSigner => "invalid_signer",
            Self::LowValue(_) => "low_value",
            Self::LowWinProb(_) => "low_win_prob",
            Self::ChannelClosed(_) => "channel_closed",
            Self::ChannelClosureTimePassed(..) => "channel_closure_time_passed",
            Self::EpochMismatch(_) => "epoch_mismatch",
            Self::IndexTooLow(_) => "index_too_low",
            Self::WrongCounterparty(_) => "wrong_counterparty",
            Self::InsufficientFunds(..) => "insufficient_funds",
        }
    }
}

/// Contains errors returned by [validate_unacknowledged_ticket](crate::validation::validate_unacknowledged_ticket).
#[derive(Debug, Clone, Error)]
#[error("validation error of {ticket}: {kind}")]
pub struct TicketValidationError {
    /// Error description.
    pub kind: ValidationErrorKind,
    /// Invalid ticket that failed to validate.
    pub ticket: Box<Ticket>,
    /// Issuer of the ticket.
    ///
    /// This value is present if at least the ticket signature validation succeeded.
    pub issuer: Option<Address>,
}

#[cfg(test)]
mod tests {
    use hopr_types::{
        crypto::prelude::{ChainKeypair, Keypair},
        internal::prelude::TicketBuilder,
        primitive::traits::BytesRepresentable,
    };

    use super::*;

    #[test]
    fn test_validation_error_kind_display() {
        let kind = ValidationErrorKind::LowWinProb(WinningProbability::ALWAYS);
        assert_eq!(
            kind.to_string(),
            format!(
                "ticket winning probability is lower than {}",
                WinningProbability::ALWAYS
            )
        );
        assert_eq!(kind.as_metric_label(), "low_win_prob");
    }

    /// The values of the `type` label of the `hopr_packet_ticket_validation_errors` metric are
    /// pinned here to catch an accidental rename; they come from the single source of truth
    /// ([ValidationErrorKind::as_metric_label]) itself.
    #[test]
    fn validation_error_kind_metric_labels_are_stable() {
        let destination = Address::new(&[0x11; Address::SIZE]);

        let kinds = [
            (ValidationErrorKind::InvalidSigner, "invalid_signer"),
            (ValidationErrorKind::LowValue(HoprBalance::zero()), "low_value"),
            (
                ValidationErrorKind::LowWinProb(WinningProbability::ALWAYS),
                "low_win_prob",
            ),
            (ValidationErrorKind::ChannelClosed(Default::default()), "channel_closed"),
            (
                ValidationErrorKind::ChannelClosureTimePassed(Default::default(), SystemTime::UNIX_EPOCH),
                "channel_closure_time_passed",
            ),
            (ValidationErrorKind::EpochMismatch(1), "epoch_mismatch"),
            (ValidationErrorKind::IndexTooLow(1), "index_too_low"),
            (
                ValidationErrorKind::WrongCounterparty(destination),
                "wrong_counterparty",
            ),
            (
                ValidationErrorKind::InsufficientFunds(Default::default(), HoprBalance::zero()),
                "insufficient_funds",
            ),
        ];

        for (kind, expected) in kinds {
            assert_eq!(kind.as_metric_label(), expected, "unexpected metric label for {kind:?}");
        }
    }

    /// The counterparty check is a rejection path reachable from an attacker-controlled ticket,
    /// so its message must name the expected destination.
    #[test]
    fn validation_error_kind_wrong_counterparty_display() {
        let destination = Address::new(&[0xAB; Address::SIZE]);
        let kind = ValidationErrorKind::WrongCounterparty(destination);

        assert!(
            kind.to_string().contains(&destination.to_string()),
            "message should name the channel destination, got: {kind}"
        );
    }

    #[test]
    fn test_ticket_validation_error_display() {
        let src = ChainKeypair::random();
        let dst = ChainKeypair::random();

        let ticket = TicketBuilder::zero_hop()
            .counterparty(&dst)
            .eth_challenge(Default::default())
            .build_signed(&src, &Default::default())
            .unwrap()
            .leak();

        let error = TicketValidationError {
            kind: ValidationErrorKind::LowWinProb(WinningProbability::default()),
            ticket: Box::new(ticket),
            issuer: None,
        };

        assert_eq!(
            error.to_string(),
            format!(
                "validation error of {ticket}: ticket winning probability is lower than {}",
                WinningProbability::ALWAYS
            )
        );
    }
}
