//! This crate defines the Application layer protocol as in [RFC-0011](https://github.com/hoprnet/rfc/tree/main/rfcs/RFC-0011-application-protocol).
//!
//! This typically runs on top of the HOPR packet protocol (as described in
//! [RFC-0004](https://github.com/hoprnet/rfc/tree/main/rfcs/RFC-0004-hopr-packet-protocol))

/// Errors that can occur during the application layer protocol.
pub mod errors;
/// The Application layer protocol version 1.
pub mod v1;

pub mod prelude {
    pub use crate::v1::{
        ApplicationData, ApplicationDataIn, ApplicationDataOut, IncomingPacketInfo, OutgoingPacketInfo, ReservedTag,
        SurbRefund, Tag,
    };
}
