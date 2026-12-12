//! Implementations of the use cases.

use core::error::Error;
use std::{
    fmt::Debug,
    ops::Deref,
};

use derive_more::derive::{
    Display,
    From,
};
use tokio::sync::mpsc; // use tokio::sync::oneshot;

use crate::{
    domain::{
        Contact,
        NodeId,
        Nonce,
        ProtocolMessage,
        SafeStateSeqNr,
        UnderlayNeighborSource,
        UnderlayNeighborUpdate,
        control::{
            ControlEvent,
            KeyRouteView,
            RoutingTableView,
        },
        protocol_message::{
            FindNodeReqData,
            dht::{
                LHTInput,
                LHTOutput,
            },
        },
    },
    use_cases::inject_messages::InjectionResult,
};

pub mod control_interface;
pub mod derive_fwd_table_entries;
pub mod derive_key_routing_entries;
pub mod distributed_hash_table;
pub mod distributed_hash_table_injector;
pub mod explicit_path_management;
pub mod failure_handling;
pub mod forward_protocol_message;
pub mod handle_api;
pub mod handle_contact_update;
pub mod handle_overlay_discovery;
pub mod inject_messages;
pub mod northbound;
pub mod overlay_neighborhood_discovery;
pub mod path_probing;
pub mod precompute_paths_and_path_ids;
pub mod vicinity_discovery;

#[doc(inline)]
pub use crate::context::UseCaseContext;
#[doc(inline)]
pub use crate::runtime::UseCaseRuntime;

/// Callback used to message back an [InjectionResult] to an injector.
///
/// This callback channel is usually used if a [ReqRspMessage](crate::domain::protocol_message::ReqRspMessage) is injected
/// into the network return the respective response message.
pub type OneshotInjectMessageCallback = mpsc::UnboundedSender<InjectionResult>; // TODO: change back to oneshot after we figured out how to eliminate the need of deriving clone

/// Enumeration representing all events a [UseCase] can handle.
#[derive(Debug, Clone, PartialEq)]
pub enum UseCaseEvent {
    Message(ProtocolMessage, UnderlayNeighborSource),
    /// A message the node with the [NodeId] sent to the NodeIP of
    /// this node via the forwarding tier, e.g., a DHT request from the previous overlay hop.
    ///
    /// It didn't come from an underlay neighbor: its source route carries no information
    /// about paths and isn't followed any further.
    NodeIpMessage(ProtocolMessage, crate::domain::NodeId),
    Timer(TimerId),
    Contact(Box<ContactEvent>),
    Vicinity(VicinityEvent),
    InjectMessage(Option<Nonce>, InjectionMessageData),
    UnderlayUpdate(UnderlayNeighborUpdate),
    API(ApiEvent),
    Northbound(northbound::NorthboundRequest),
    /// The forwarding tier dropped a data packet with an obsolete path.
    DroppedPacket(crate::domain::protocol_event::DroppedPacket),
}

/// Protocol message data to inject into the network.
#[derive(Debug, Clone)]
pub enum InjectionMessageData {
    FindNode(FindNodeReqData, NodeId),
    Store(StoreInjectData<LHTInput>, OneshotInjectMessageCallback),
    Fetch(FetchInjectData, OneshotInjectMessageCallback),
}

impl PartialEq for InjectionMessageData {
    fn eq(&self, other: &Self) -> bool {
        match self {
            Self::FindNode(data, target) => {
                if let Self::FindNode(other_data, other_target) = other {
                    return data == other_data && target == other_target;
                }
            }
            Self::Store(data, sender) => {
                if let Self::Store(other_data, other_sender) = other {
                    return data == other_data && sender.same_channel(other_sender);
                }
            }
            Self::Fetch(data, sender) => {
                if let Self::Fetch(other_data, other_sender) = other {
                    return data == other_data && sender.same_channel(other_sender);
                }
            }
        }

        false
    }
}

#[derive(Debug, Clone)]
pub enum ApiEvent {
    LocalHashTable(mpsc::UnboundedSender<Vec<(NodeId, LHTOutput)>>),
    ULNTable(mpsc::UnboundedSender<String>),
    RoutingTable(mpsc::UnboundedSender<String>),
    VicinityGraph(mpsc::UnboundedSender<String>),
    /// Structured view of the routing table for the control interface.
    RoutingTableView(mpsc::UnboundedSender<RoutingTableView>),
    /// Underlay neighbors with a link working in both directions, with the state sequence
    /// number of the underlay neighbor table.
    UnderlayNeighbors(mpsc::UnboundedSender<(Vec<NodeId>, SafeStateSeqNr)>),
    /// The route of packets to the key in the data plane.
    KeyRoute(NodeId, mpsc::UnboundedSender<KeyRouteView>),
    /// Subscribes to changes of the routing state until the receiver is dropped.
    Subscribe(mpsc::UnboundedSender<ControlEvent>),
}

impl PartialEq for ApiEvent {
    fn eq(&self, other: &Self) -> bool {
        match self {
            ApiEvent::LocalHashTable(sender) => {
                if let ApiEvent::LocalHashTable(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::ULNTable(sender) => {
                if let ApiEvent::ULNTable(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::RoutingTable(sender) => {
                if let ApiEvent::RoutingTable(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::VicinityGraph(sender) => {
                if let ApiEvent::VicinityGraph(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::RoutingTableView(sender) => {
                if let ApiEvent::RoutingTableView(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::UnderlayNeighbors(sender) => {
                if let ApiEvent::UnderlayNeighbors(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
            ApiEvent::KeyRoute(key, sender) => {
                if let ApiEvent::KeyRoute(other_key, other_sender) = other {
                    return key == other_key && sender.same_channel(other_sender);
                }
            }
            ApiEvent::Subscribe(sender) => {
                if let ApiEvent::Subscribe(other_sender) = other {
                    return sender.same_channel(other_sender);
                }
            }
        }

        false
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct StoreInjectData<D: Debug> {
    pub handle: NodeId,
    pub data: D,
    pub restore: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FetchInjectData {
    pub handle: NodeId,
}

/// Contact Events which can be handled by UseCases.
///
/// This is only a subset of [RoutingTableEvent](crate::domain::routing_table::observable_routing_table::RoutingTableEvent) as a UseCase should not react to
/// all kinds of [RoutingTableEvent](crate::domain::routing_table::observable_routing_table::RoutingTableEvent)s.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ContactEvent {
    New(Contact),
    Proposed(Contact),
    Updated {
        new: Box<Contact>,
        old: Box<Contact>,
    },
    Removed(Contact),
    BucketUpdated(usize),
    NewBucket(usize),
}

/// Events signaling changes in the vicinity of the node.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum VicinityEvent {
    /// A node in the vicinity was considered stale.
    Removed(NodeId),
    /// The StateSeqNr of the running routing daemon changed because the
    /// underlay vicinity changed.
    SSNChanged,
    /// Nodes or links added or removed
    Changed,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Display)]
pub struct TimerId(usize);

impl From<usize> for TimerId {
    fn from(value: usize) -> Self {
        Self(value)
    }
}

impl Deref for TimerId {
    type Target = usize;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Enumeration representing all events a [UseCase] can broadcasted by the [UseCaseRuntime].
///
/// To broadcast events see [UseCaseRuntime::broadcast_event].
#[derive(Debug, Clone, Eq, PartialEq, From)]
pub enum BroadcastableUseCaseEvent {
    Message(ProtocolMessage),
    Contact(Box<ContactEvent>),
    Vicinity(VicinityEvent),
}

impl From<BroadcastableUseCaseEvent> for UseCaseEvent {
    fn from(value: BroadcastableUseCaseEvent) -> Self {
        match value {
            BroadcastableUseCaseEvent::Message(protocol_message) => {
                UseCaseEvent::Message(protocol_message, UnderlayNeighborSource::Local)
            }
            BroadcastableUseCaseEvent::Contact(contact_event) => {
                UseCaseEvent::Contact(contact_event)
            }
            BroadcastableUseCaseEvent::Vicinity(vicinity_event) => {
                UseCaseEvent::Vicinity(vicinity_event)
            }
        }
    }
}

/// The state of a [UseCase] which is used to determine if a [UseCase] reached an unrecoverable state.
pub trait UseCaseState {
    fn is_error(&self) -> bool;
}

/// A default [UseCaseState] implementation for a [UseCase] which doesn't have timers
/// or other states.
///
/// The opposite of a reactive [UseCase] is the active [UseCase] which has more
/// states and e.g. creates timers.
///
/// A reactive [UseCase] is either idle and waits for incoming events or is in
/// unrecoverable error state.
#[derive(Debug, Eq, PartialEq, Clone, Default)]
pub enum ReactiveUseCaseState {
    /// The [UseCase] is waiting for incoming events.
    #[default]
    Idle,
    /// The [UseCase] reached an unrecoverable error state.
    Error,
}

impl UseCaseState for ReactiveUseCaseState {
    fn is_error(&self) -> bool {
        self == &Self::Error
    }
}

/// Error provided as goto Error for [UseCase]s when no error can occur.
#[derive(Debug, Eq, PartialEq, Clone, Display)]
#[display("This error can never occur because it's a zero-variant enum")]
pub enum NeverError {}

impl Error for NeverError {}

/// Returned by [EventHandler::handle_event].
///
/// Either means a [UseCaseEvent] was handled and should not delegated to the remaining use cases
/// or it was not handled and can be delegated.
#[derive(Debug)]
pub enum HandlingResult {
    /// A [UseCaseEvent] must not be delegated to the other [UseCase]s.
    Handled,
    /// A [UseCaseEvent] can be delegated to the other [UseCase]s.
    NotHandled,
}

/// An EventHandler handles events in some context and returns a value of type `Value` or an error
/// of type `Error`.
pub trait EventHandler {
    type Context;
    type Error;
    type Value;

    fn handle_event(
        &mut self,
        context: &Self::Context,
        event: UseCaseEvent,
    ) -> Result<Self::Value, Self::Error>;
}

/// A UseCase is an [EventHandler] which can be started in a given [UseCaseContext], has a
/// [UseCaseState] and either returns a predefined Value or Error type.
pub trait UseCase: EventHandler {
    type State: UseCaseState + Sized;

    fn start(&mut self, context: &Self::Context) -> Result<(), Self::Error>;
    fn state(&self) -> &Self::State;
}
