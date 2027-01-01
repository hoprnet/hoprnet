use hopr_api::{
    Address,
    types::{
        crypto::{prelude::HalfKeyChallenge, types::OffchainPublicKey},
        internal::prelude::{ChannelId, Ticket},
        primitive::balance::HoprBalance,
    },
};
use hopr_crypto_packet::errors::TicketValidationError;
use thiserror::Error;

/// Error that can occur when processing an incoming packet.
#[derive(Debug, strum::EnumIs, strum::EnumTryAs, Error)]
pub enum IncomingPacketError<E: std::error::Error> {
    /// Packet is not decodable.
    ///
    /// Such errors are fatal and therefore the packet cannot be acknowledged.
    #[error("packet is not decodable: {0}")]
    Undecodable(E),
    /// Packet is decodable but cannot be processed due to other reasons.
    ///
    /// Such errors are protocol-related and packets must be acknowledged.
    #[error("packet from {0} decodable, but cannot be processed: {1}")]
    ProcessingError(Box<OffchainPublicKey>, E),
    /// Packet is decodable, but the ticket is invalid.
    #[error("packet from {0} is decodable, but the ticket is invalid: {1}")]
    InvalidTicket(Box<OffchainPublicKey>, TicketValidationError),
    /// Packet is decodable, but its issuer already used the ticket index, or the index is too old to tell or of a
    /// past epoch.
    ///
    /// Carries the rejected ticket and its issuer, so that the rejection can be reported.
    #[error("packet from {0} is decodable, but its ticket index is already used, too old or of a past epoch")]
    DuplicateTicketIndex(Box<OffchainPublicKey>, Box<Ticket>, Address),
    /// Packet is a replay of one already seen.
    ///
    /// Unlike [`IncomingPacketError::ProcessingError`], this comes from the replay token: usually detected before
    /// the header MAC is verified, so the packet is unauthenticated, but also when a concurrent decode of the same
    /// packet recorded the token first - and in that case the packet *has* authenticated. Either way it must not be
    /// acknowledged: acknowledging an unauthenticated copy pays for a packet nobody has proved, and acknowledging
    /// the authenticated loser re-pays for one whose original delivery was already acknowledged. Both would also
    /// hide from the sender that its retransmission - which carries a fresh token - is the one to deliver.
    #[error("packet from {0} is a replay")]
    Replay(Box<OffchainPublicKey>),
}

impl<E: std::error::Error> IncomingPacketError<E> {
    /// Packet is undecodable and should NOT be acknowledged.
    pub fn undecodable<Err: Into<E>>(error: Err) -> Self {
        Self::Undecodable(error.into())
    }
}

#[derive(Error, Debug, strum::EnumIs)]
pub enum HoprProtocolError {
    #[error("packet is in invalid state: {0}")]
    InvalidState(&'static str),

    #[error("cannot decode the sender address of the packet")]
    InvalidSender,

    #[error("failed to resolve chain key or packet key")]
    KeyNotFound,

    #[error("channel {0} does not have at least {1} to create a ticket")]
    OutOfFunds(ChannelId, HoprBalance),

    #[error("outgoing ticket of face value {amount} exceeds the remaining cumulative exposure on channel {channel_id}")]
    OutgoingTicketExposureExceeded { channel_id: ChannelId, amount: HoprBalance },

    #[error("observed channel state for channel {0} belongs to an older epoch")]
    StaleOutgoingChannel(ChannelId),

    #[error("issuer {issuer} has expired unacknowledged value {debt}, exceeding the limit {limit}")]
    IssuerBadDebt {
        issuer: Address,
        debt: HoprBalance,
        limit: HoprBalance,
    },

    #[error("relayed packet path position {path_pos} exceeds the maximum relay position {max}")]
    InvalidPathPosition { path_pos: u8, max: u8 },

    #[error("failed to find channel {0} -> {1}")]
    ChannelNotFound(Address, Address),

    #[error("could not find unacknowledged ticket for challenge {0}")]
    UnacknowledgedTicketNotFound(HalfKeyChallenge),

    /// The incoming ticket's index was already used, is too old to be told apart from a used one, or belongs to a
    /// past epoch; internal to the decoder, which turns it into [`IncomingPacketError::DuplicateTicketIndex`].
    #[error("ticket index is already used")]
    ReservedTicketIndex(Box<Ticket>, Address),

    #[error("chain resolver error: {0}")]
    ResolverError(#[source] anyhow::Error),

    #[error("ticket factory error: {0}")]
    TicketFactoryError(#[source] anyhow::Error),

    #[error(transparent)]
    TicketValidationError(#[from] TicketValidationError),

    #[error(transparent)]
    CoreTypesError(#[from] hopr_api::types::internal::errors::CoreTypesError),

    #[error(transparent)]
    PacketError(#[from] hopr_crypto_packet::errors::PacketError),

    #[error(transparent)]
    GeneralError(#[from] hopr_api::types::primitive::errors::GeneralError),

    #[error("rayon thread pool queue full: {0}")]
    SpawnError(#[from] hopr_utils::parallelize::cpu::SpawnError),
}

impl HoprProtocolError {
    /// Convenience method to create chain resolver error.
    pub fn resolver<E: Into<anyhow::Error>>(e: E) -> Self {
        Self::ResolverError(e.into())
    }

    /// Convenience method to create ticket factory error.
    pub fn ticket_factory<E: Into<anyhow::Error>>(e: E) -> Self {
        Self::TicketFactoryError(e.into())
    }
}
