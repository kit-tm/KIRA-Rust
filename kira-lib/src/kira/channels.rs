//! Dedicated [Tokio](tokio) synchronization primitives for interaction of
//! the KIRA routing protocol [R²/KAD](kira_r2kad::R2Kad) and dependent components.
//!
//! The dedicated channels are grouped by [Input] and
//! [Output] event channels:
//!
//! 1. [R2KadInputChannels]: Collection of all types of input channels.
//! 2. [R2KadOutputChannels]: Composed of output
//!
//! # Components
//!
//! The components necessary to provide a complete KIRA implementation based
//! on the routing protocol implementation are:
//!
//! - receiver of [messages](ProtocolMessage) from underlay neighbors
//! - sender of [messages](ProtocolMessage) to underlay neighbors
//! - observer of underlay neighborhood changes
//! - fast forwarding tier (see: [kira_forwarding])
//! - depending on the fast forwarding tier special information providers
//!   of underlay neighbors are needed (typically link-layer information)
//!   but they only interact with the forwarding tier and those are
//!   not represented in channels but type contracts by the forwarding tier.
//!   (see: [kira_forwarding::underlay])

use std::time::Instant;

use kira_forwarding::domain::r2kad::ForwardingTablesUpdate;
use kira_r2kad::domain::{
    ProtocolMessage,
    UnderlayNeighborUpdate,
    protocol_event::{
        DebugEvent,
        DroppedPacket,
        NorthboundRequest,
    },
};
pub use kira_r2kad::{
    Input,
    Output,
};
use tokio::sync::mpsc::{
    Receiver,
    Sender,
    error::SendError,
};
use tracing::Span;

use crate::io::{
    receiver::{
        MessageSource,
        ReceivedMessage,
    },
    sender::MessageDestination,
};

/// [Receiver] of [ProtocolMessages](ProtocolMessage) with the source
/// [UnderlayNeighborId](kira_r2kad::domain::UnderlayNeighborId) and the time of receipt.
///
/// See [crate::io::receiver] for implementations of message receivers.
/// This [Receiver] is used in the [R2KadInputChannels] to construct [Input::Message] events.
pub type MessageReceiver = Receiver<ReceivedMessage>;
/// [Receiver] of [ApiEvents](kira_r2kad::use_cases::ApiEvent).
///
/// This [Receiver] is used in the [R2KadInputChannels] to construct [DebugEvents](DebugEvent) for [Input::Debug].
pub type DebugReceiver = Receiver<DebugEvent>;
/// [Receiver] of [UnderlayNeighborUpdates](UnderlayNeighborUpdate).
///
/// [UnderlayNeighborUpdates](UnderlayNeighborUpdate) can be obtained using the
/// [UnderlayNeighborUpdatesRx](crate::underlay::UnderlayNeighborUpdatesRx) stream
/// constructed using [crate::underlay::observe_underlay].
/// This [Receiver] is used in the [R2KadInputChannels] to construct [Input::UnderlayUpdate] events.
pub type UnderlayReceiver = Receiver<UnderlayNeighborUpdate>;
/// [Receiver] of [NorthboundRequests](NorthboundRequest) of overlay applications.
///
/// This [Receiver] is used in the [R2KadInputChannels] to construct [Input::Northbound] events.
pub type NorthboundReceiver = Receiver<NorthboundRequest>;

/// [Receiver] of the data packets the forwarding tier dropped because of an unknown PathIP.
///
/// This [Receiver] is used in the [R2KadInputChannels] to construct [Input::DroppedPacket] events.
pub type DroppedPacketReceiver = Receiver<DroppedPacket>;
/// [Sender] of [ProtocolMessages](ProtocolMessage) to a [MessageDestination].
///
/// See [crate::io::sender] for implementations of message senders.
/// This [Sender] is used in [R2KadOutputChannels] for processing [Output::SendProtocolMessage] events.
pub type MessageSender = Sender<(ProtocolMessage, MessageDestination, Span)>;
/// [Sender] of [ForwardingTablesUpdates](ForwardingTablesUpdate).
///
/// This [Sender] is used in [R2KadOutputChannels] for processing [Output::UpdateForwardingTables] events.
pub type ForwardingSender = Sender<(ForwardingTablesUpdate, Span)>;

/// Instance input channels.
#[derive(Debug)]
#[allow(missing_docs)]
pub struct R2KadInputChannels {
    pub debug: DebugReceiver,
    pub protocol_input: MessageReceiver,
    pub underlay: UnderlayReceiver,
    /// Requests of overlay applications (optional).
    pub northbound: Option<NorthboundReceiver>,
    /// Only forwarding tiers reporting dropped packets provide it.
    pub dropped_packets: Option<DroppedPacketReceiver>,
}

/// Instance output channels.
#[derive(Debug)]
#[allow(missing_docs)]
pub struct R2KadOutputChannels {
    pub protocol: MessageSender,
    pub forwarding: Option<ForwardingSender>,
}

/// Aggregates all [input channels](R2KadInputChannels) into one [InputSender].
///
/// The [InputSender] can then be used to drive the progress of the routing protocol.
/// Returns the input with the time it was received: for protocol messages the time the
/// socket received them, otherwise now.
// TRACE: a span for every input
#[tracing::instrument(level = tracing::Level::TRACE, target = "kira", skip_all)]
pub(super) async fn input_fan_in(
    input_channels: &mut R2KadInputChannels,
) -> Option<(Input, Instant)> {
    let input = tokio::select! {
        biased; // poll in order
        Some(underlay_update) = input_channels.underlay.recv() => {
            Input::UnderlayUpdate(underlay_update)
        }
        Some((msg, source, received_at)) = input_channels.protocol_input.recv() => {
            let input = match source {
                MessageSource::UnderlayNeighbor(ulnid) => Input::Message(msg, ulnid),
                MessageSource::NodeIp(sender) => Input::NodeIpMessage(msg, sender),
            };
            return Some((input, received_at));
        }
        Some(request) = recv_optional(&mut input_channels.northbound) => {
            Input::Northbound(request)
        }
        Some(api) = input_channels.debug.recv() => {
            Input::Debug(api)
        }
        Some(dropped) = recv_optional(&mut input_channels.dropped_packets) => {
            Input::DroppedPacket(dropped)
        }
        else => return None,
    };

    Some((input, Instant::now()))
}

/// Receives from the optional [Receiver]: [None] (disabling the branch of the
/// [select](tokio::select)) if there is none or it is closed, which also removes it.
async fn recv_optional<T>(receiver: &mut Option<Receiver<T>>) -> Option<T> {
    let value = receiver.as_mut()?.recv().await;
    if value.is_none() {
        *receiver = None;
    }
    value
}

/// Distributes all [Output] events by an [OutputReceiver] to the dedicated [output
/// channels](R2KadOutputChannels).
///
/// The [OutputReceiver] can be used to listen to output of the routing protocol.
pub(super) async fn output_fan_out(
    output: Output,
    output_channels: &mut R2KadOutputChannels,
) -> Option<()> {
    let kira_span = Span::current();
    match output {
        kira_r2kad::Output::SendProtocolMessage(pm, ulnid) => {
            let dest = MessageDestination::Underlay(ulnid);
            let send_result = output_channels.protocol.send((pm, dest, kira_span)).await;
            if send_result.is_err() {
                tracing::error!(target: "kira", "protocol sending channel closed for ulnid {}, error: {:?}", ulnid, send_result);
                return None;
            }
        }
        kira_r2kad::Output::SendToNodeIp(pm, node) => {
            let dest = MessageDestination::NodeIp(node);
            let send_result = output_channels.protocol.send((pm, dest, kira_span)).await;
            if send_result.is_err() {
                tracing::error!(target: "kira", "protocol sending channel closed for NodeIP of {}, error: {:?}", node, send_result);
                return None;
            }
        }
        kira_r2kad::Output::UpdateForwardingTables(update) => {
            let Some(ref forwarding) = output_channels.forwarding else {
                tracing::trace!(target: "kira", "Ignoring forwarding tables update: {}", update);
                return Some(());
            };
            if let Err(SendError((update, _))) = forwarding.send((update, kira_span)).await {
                tracing::error!(
                    target: "kira",
                    ?update,
                    "forwarding tables update can't be delivered because channel is closed",
                );
                let _ = output_channels.forwarding.take();
                return None;
            }
        }
    }
    Some(())
}
