//! Error types shared across the mixer implementations.

/// Error returned by a mixer channel sender.
#[derive(Clone, Debug, thiserror::Error)]
pub enum SenderError {
    /// The channel is closed because the receiver was dropped.
    #[error("Channel is closed")]
    Closed,
    /// The channel buffer is full (`capacity` reached). Returned only by an immediate send that
    /// did not poll for readiness; a `start_send` after a successful `poll_ready` cannot get it.
    #[error("Channel buffer is full")]
    Full,
}
