//! Tasks connecting the components of KIRA with the channels of [Kira](super::Kira).
//!
//! Each function spawns a [tokio] task driving one component and returns the end of its
//! channel for [R2KadInputChannels](super::channels::R2KadInputChannels) or
//! [R2KadOutputChannels](super::channels::R2KadOutputChannels).

use std::fmt::Debug;

use kira_forwarding::{
    AsyncForwardingTables,
    tables::{
        AsyncKeyTable,
        AsyncNodeIdTable,
        AsyncPathIdTable,
        handle_r2kad_request,
    },
};
use tokio::sync::mpsc;
use tracing::Instrument;

use super::channels::{
    ForwardingSender,
    MessageReceiver,
    MessageSender,
};
use crate::io::{
    receiver::{
        AsyncProtocolMessageReceiver,
        error::RecvError,
    },
    sender::{
        AsyncProtocolMessageSender,
        error::SenderError,
    },
};

/// Buffer sizes of the channels between R²/KAD and its components, see
/// [Kira::with_components](super::Kira::with_components).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelConfig {
    /// Buffer size of received messages.
    pub recv_message: usize,
    /// Buffer size of messages to send.
    ///
    /// Small to induce back-pressure to R²/KAD if the message sender can't cope with the
    /// amount.
    pub send_message: usize,
    /// Buffer size of the updates of the forwarding tables.
    ///
    /// Large so R²/KAD doesn't stall if e.g. a link failure produces many updates.
    pub forwarding: usize,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            recv_message: 16,
            send_message: 16,
            forwarding: 128,
        }
    }
}

/// Spawns the task applying the updates of R²/KAD to `forwarding_tables`.
pub(super) fn spawn_forwarding_tables<FT, FTE>(
    mut forwarding_tables: FT,
    buffer: usize,
) -> ForwardingSender
where
    FT: AsyncForwardingTables + 'static,
    FT: AsyncNodeIdTable<Error = FTE>,
    FT: AsyncPathIdTable<Error = FTE>,
    FT: AsyncKeyTable<Error = FTE>,
    FTE: std::error::Error,
{
    let (updates_tx, mut updates_rx) = mpsc::channel(buffer);
    tokio::task::Builder::new()
        .name("KIRA: Forwarding Tables Channel")
        .spawn(async move {
            while let Some((update, kira_span)) = updates_rx.recv().await {
                let description = format!("{update}");
                if let Err(e) = handle_r2kad_request(&mut forwarding_tables, update)
                    .instrument(kira_span)
                    .await
                {
                    log::error!(target: "forwarding_tables", "Handling a ForwardingTablesUpdate failed: {e} [{description}]");
                }
            }
        })
        .unwrap();
    updates_tx
}

/// Spawns the task relaying the protocol messages received by `receiver` to R²/KAD.
pub(super) fn spawn_message_receiver(
    mut receiver: impl AsyncProtocolMessageReceiver + Debug + 'static,
    buffer: usize,
) -> MessageReceiver {
    let (messages_tx, messages_rx) = mpsc::channel(buffer);
    tokio::task::Builder::new()
        .name("KIRA: Protocol Message Receiver channel")
        .spawn(async move {
            while let Some(recv) = receiver.recv().await {
                match recv {
                    Ok(msg) => {
                        let _ = messages_tx.send(msg).await;
                    }
                    Err(RecvError::Closed) => {
                        log::debug!(target: "kira", "Protocol message receiver closed");
                        break;
                    }
                    Err(other_error) => {
                        log::error!(target: "kira", "Error on receiving protocol messages: {other_error}")
                    }
                }
            }
            log::debug!(target: "kira", "Protocol message receiver finished: {receiver:?}");
        })
        .unwrap();
    messages_rx
}

/// Spawns the task sending the protocol messages of R²/KAD with `sender`.
pub(super) fn spawn_message_sender(
    mut sender: impl AsyncProtocolMessageSender + Debug + 'static,
    buffer: usize,
) -> MessageSender {
    let (messages_tx, mut messages_rx) = mpsc::channel(buffer);
    tokio::task::Builder::new()
        .name("KIRA: Protocol Message Sender channel")
        .spawn(async move {
            while let Some((msg, dest, kira_span)) = messages_rx.recv().await {
                match sender.send_message(msg, dest).instrument(kira_span).await {
                    Ok(()) => {}
                    Err(SenderError::Closed) => {
                        log::debug!(target: "kira", "Protocol message sender closed: {}", SenderError::Closed);
                        break;
                    }
                    Err(other_error) => {
                        kira_r2kad::rate_limited!(|suppressed| log::error!(
                            target: "kira",
                            "Sending protocol message failed: {other_error} ({suppressed} similar messages suppressed)"
                        ))
                    }
                }
            }
            log::warn!(target: "kira", "Channel for sending protocol messages closed");
        })
        .unwrap();
    messages_tx
}
