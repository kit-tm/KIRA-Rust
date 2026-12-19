//! Traits and implementations for receiving [ProtocolMessages](kira_r2kad::domain::ProtocolMessage).

use error::*;
pub use kira_r2kad::domain::{
    InterfaceId,
    ProtocolMessage,
    UnderlayNeighborId,
};

#[cfg(feature = "udp-tokio")]
mod timestamp;
#[cfg(feature = "udp-tokio")]
pub mod udp_tokio;

///
/// Receives [ProtocolMessage]s of other Nodes.
///
/// Converts a [ProtocolMessage] formatted by its corresponding
/// [ProtocolMessageSender](super::sender::ProtocolMessageSender) back
/// to a [ProtocolMessage] and returns it.
#[trait_variant::make(AsyncProtocolMessageReceiver: Send)]
pub trait LocalAsyncProtocolMessageReceiver {
    /// Receives a [ProtocolMessage] and the [Instant](std::time::Instant) it was received.
    ///
    /// Waits until a new [ProtocolMessage] arrived.
    /// Returns an Error if receiving failed.
    /// Returns [None] if no messages will be received from this [AsyncProtocolMessageReceiver] anymore.
    async fn recv(&mut self) -> Option<Result<ReceivedMessage, RecvError>>;
}

/// A received [ProtocolMessage], the [UnderlayNeighborId] it was received from and when.
///
/// The time of receipt may be well before the message is processed, e.g., if it waited in the
/// receive buffer of the socket.
pub type ReceivedMessage = (ProtocolMessage, UnderlayNeighborId, std::time::Instant);

/// Errors for message receivers
pub mod error {
    use std::{
        collections::HashSet,
        io,
    };

    use derive_more::with_trait::{
        Display,
        Error,
    };
    use kira_r2kad::domain::InterfaceId;

    /// Error type for [AsyncProtocolMessageReceiver::recv](super::AsyncProtocolMessageReceiver::recv)
    #[derive(Debug, Display, Error)]
    pub enum RecvError {
        /// Signals that one or many interfaces stopped working.
        ///
        /// This doesn't signal that the receiver stops operating.
        #[display("Interfaces {_0:?} stopped working")]
        InterfacesDown(#[error(ignore)] HashSet<InterfaceId>),
        /// Signals that no more messages will be received from this receiver.
        #[display("Receiver closed")]
        Closed,
        /// The I/O-Layer returned some error.
        IoError(io::Error),
    }

    impl From<io::Error> for RecvError {
        fn from(err: io::Error) -> Self {
            RecvError::IoError(err)
        }
    }
}
