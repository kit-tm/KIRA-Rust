//! Bindings of the northbound [varlink](https://varlink.org) interface of KIRA,
//! [`edu.kit.tm.telematics.kira`](INTERFACE).
//!
//! kirad serves the interface (`kira_lib::varlink`). Overlay applications such as the DHT
//! module use it to learn what they require from KIRA.
//!
//! - The wire types of the interface, as described by [IDL].
//! - [View]: views of the routing state (e.g. [RoutingTableView]) as untyped `object`s.
//! - [client]: the client of the interface, in domain types.
//! - [Address]: varlink addresses `unix:PATH` and `unix:@NAME`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub use kira_r2kad::domain::control::{
    KeyRouteView,
    RoutingTableView,
    UnderlayNeighborStateView,
    UnderlayNeighborTableView,
    UnderlayNeighborView,
    VicinityGraphView,
};
use serde::{
    Deserialize,
    Serialize,
};
use zlink::introspect;

mod address;
pub mod client;
pub use address::{
    Address,
    AddressParseErr,
};

/// Name of the varlink interface.
pub const INTERFACE: &str = "edu.kit.tm.telematics.kira";

/// Description of the interface in the varlink interface definition language.
pub const IDL: &str = include_str!("edu.kit.tm.telematics.kira.varlink");

/// Default address of the service of kirad.
pub const DEFAULT_ADDRESS: &str = "unix:/run/edu.kit.tm.telematics.kira";

/// An overlay contact of the routing table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
pub struct Contact {
    /// NodeID of the contact.
    pub node_id: String,
    /// IPv6 address of the contact reachable via the fast-forwarding tier.
    pub address: String,
    /// Whether the contact is currently valid (reachable).
    pub valid: bool,
    /// Overlay path from this node to the contact.
    /// Starts with an underlay neighbor and ends with the contact.
    pub path: Vec<String>,
}

/// Kind of a contact notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
#[serde(rename_all = "lowercase")]
#[zlink(rename_all = "lowercase")]
#[allow(missing_docs)]
pub enum ContactEventKind {
    Valid,
    Invalid,
    Removed,
    Replaced,
}

/// Contact notification (KIRA-3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
#[allow(missing_docs)]
pub struct ContactEvent {
    pub kind: ContactEventKind,
    /// The affected contact. For `replaced` this is the new contact.
    pub contact: Contact,
    /// For `replaced` only: the contact that has been replaced by `contact`.
    pub replaced: Option<Contact>,
}

/// State of the link to an underlay neighbor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
#[serde(rename_all = "lowercase")]
#[zlink(rename_all = "lowercase")]
pub enum UnderlayNeighborState {
    /// Only the underlay neighbor's messages were received so far.
    Tentative,
    /// The link works in both directions.
    Bidirectional,
}

impl UnderlayNeighborState {
    /// Whether the link of `neighbor` is in this state.
    pub fn matches(self, neighbor: &UnderlayNeighborView) -> bool {
        matches!(
            (self, neighbor.state),
            (Self::Tentative, UnderlayNeighborStateView::Tentative)
                | (
                    Self::Bidirectional,
                    UnderlayNeighborStateView::Bidirectional
                )
        )
    }
}

/// Reply of `GetNodeId`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct NodeIdReply {
    pub node_id: String,
    pub address: String,
}

/// Reply of `Closest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct ClosestReply {
    pub contacts: Vec<Contact>,
}

/// Reply of `NextHop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct NextHopReply {
    pub next_hop: Option<Contact>,
}

/// Reply of `GetContact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct GetContactReply {
    pub contact: Option<Contact>,
}

/// A view of the routing state of kirad, an `object` of the interface.
///
/// The views are defined by kira-r2kad (e.g. [RoutingTableView]) and laid out by serde, as
/// on the control socket of kirad: NodeIDs are hexadecimal strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct View<T>(pub T);

impl<T> introspect::Type for View<T> {
    const TYPE: &'static zlink::idl::Type<'static> = &zlink::idl::Type::ForeignObject;
}

/// Reply of `GetRoutingTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct RoutingTableReply {
    pub routing_table: View<RoutingTableView>,
}

/// Reply of `GetUnderlayNeighborTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct UnderlayNeighborTableReply {
    pub underlay_neighbor_table: View<UnderlayNeighborTableView>,
}

/// Reply of `GetVicinityGraph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct VicinityGraphReply {
    pub vicinity_graph: View<VicinityGraphView>,
}

/// Reply of `GetNodeInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct NodeInfoReply {
    pub node_id: String,
    pub address: String,
    pub node_ip_prefix: String,
    pub path_ip_prefix: String,
    pub key_ip_prefix: String,
    pub key_routing: bool,
}

/// Reply of `KeyRoute`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct KeyRouteReply {
    pub key_route: View<KeyRouteView>,
}

/// Reply of `MonitorRoutingTable`, one per notification: exactly one field is set.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct MonitorRoutingTableReply {
    pub contact: Option<ContactEvent>,
    pub routing_table: Option<View<RoutingTableView>>,
    pub bucket: Option<u32>,
    pub underlay_neighbor_table: Option<View<UnderlayNeighborTableView>>,
}

/// Errors of the interface.
#[derive(Debug, Clone, PartialEq, Eq, zlink::ReplyError, introspect::ReplyError)]
#[zlink(interface = "edu.kit.tm.telematics.kira")]
pub enum KiraError {
    /// The given NodeID or key is malformed.
    #[allow(missing_docs)]
    InvalidNodeId { node_id: String },
    /// An argument is out of range.
    #[allow(missing_docs)]
    InvalidArgument { argument: String },
    /// The method has to be called with the `more` flag.
    ExpectedMore,
    /// The routing daemon is not able to answer the request.
    Unavailable,
}
