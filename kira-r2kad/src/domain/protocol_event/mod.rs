//! Events for interaction with the routing protocol R²/KAD.

pub mod forwarding;

use std::net::Ipv6Addr;

#[doc(inline)]
pub use forwarding::{
    ForwardingTablesUpdate,
    NodeIdTableUpdate,
    PathIdTableUpdate,
};

#[doc(inline)]
pub use crate::use_cases::northbound::{
    MonitorEvent,
    Subscription,
    SubscriptionId,
};
use crate::{
    domain::{
        NodeId,
        protocol_message::ProtocolMessage,
        underlay::{
            UnderlayNeighborDestination,
            UnderlayNeighborId,
            UnderlayNeighborUpdate,
        },
    },
    use_cases::UseCaseEvent,
};

/// Events to externally control the [R2Kad](crate::R2Kad) protocol instance.
#[derive(Debug, Clone)]
pub enum Input {
    /// Received a new protocol message via the specified
    /// [underlay neighbor connection](UnderlayNeighborId).
    Message(ProtocolMessage, UnderlayNeighborId),
    /// Some underlay connections where changed.
    UnderlayUpdate(UnderlayNeighborUpdate),
    /// Subscription of an overlay application (e.g., the DHT module) via the
    /// [northbound interface](crate::use_cases::northbound).
    ///
    /// Notified by [Output::Notification]s with the same [SubscriptionId] until it is ended by
    /// [Input::Unsubscribe].
    Subscribe(SubscriptionId, Subscription),
    /// Ends the subscription: no-op if there is none with this [SubscriptionId].
    Unsubscribe(SubscriptionId),
    /// The forwarding tier dropped a data packet because its PathIP is unknown.
    DroppedPacket(DroppedPacket),
    ///// Failed to send a requested [ProtocolMessage].
    //SendFailed(ProtocolMessage, UnderlayNeighborId),
}

/// A data packet the forwarding tier of this node dropped because it has no entry for its
/// PathIP, e.g., as the link to the next hop failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedPacket {
    /// The node that encapsulated the packet with the PathIP, i.e., its last overlay hop,
    /// which used an obsolete path.
    pub encapsulator: NodeId,
    /// The unknown PathIP, i.e., the PathId of the remaining path at this node (first 112
    /// bits, see [IpPrefixes::path_ip](crate::domain::IpPrefixes::path_ip)).
    pub path_ip: Ipv6Addr,
    /// Destination of the encapsulated packet, if it is a NodeIP.
    pub destination: Option<NodeId>,
}

/// Events from the [R2Kad](crate::R2Kad) protocol to respond to.
#[derive(Debug, Clone)]
pub enum Output {
    /// Send a protocol message via the specified
    /// [underlay neighbor connection](UnderlayNeighborId).
    SendProtocolMessage(ProtocolMessage, UnderlayNeighborDestination),
    /// Request to update information in the forwarding functionality.
    UpdateForwardingTables(ForwardingTablesUpdate),
    /// Notify the subscriber of the [Input::Subscribe] `id` about `event`.
    Notification {
        /// The subscription.
        id: SubscriptionId,
        /// What changed.
        event: MonitorEvent,
    },
}

impl From<Input> for UseCaseEvent {
    fn from(value: Input) -> Self {
        match value {
            Input::Message(pm, ulnid) => Self::Message(pm, ulnid.into()),
            Input::UnderlayUpdate(up) => Self::UnderlayUpdate(up),
            Input::Subscribe(id, subscription) => Self::Subscribe(id, subscription),
            Input::Unsubscribe(id) => Self::Unsubscribe(id),
            Input::DroppedPacket(dropped) => Self::DroppedPacket(dropped),
        }
    }
}
