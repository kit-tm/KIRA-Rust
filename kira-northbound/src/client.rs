//! Client of the northbound interface of kirad (`edu.kit.tm.telematics.kira`).
//!
//! [KiraClient] provides what overlay applications require from KIRA in domain types.
//! [NorthboundProxy] offers the raw calls with the wire types.
//!
//! A [KiraClient] owns one connection and handles one call at a time.
//! [monitor_routing_table](KiraClient::monitor_routing_table) and
//! [monitor_contacts](KiraClient::monitor_contacts) occupy the connection for as long as the
//! stream lives, so use a separate client for them.

use std::{
    io,
    net::Ipv6Addr,
    str::FromStr,
};

use derive_more::{
    Display,
    Error,
    From,
};
use futures::{
    Stream,
    StreamExt,
};
use kira_r2kad::domain::{
    Ipv6Prefix16,
    NodeId,
};
pub use kira_r2kad::use_cases::northbound::MonitorSelection;

// the wire types are named like the domain types of the client
use crate::{
    self as wire,
    Address,
};

/// Calls of `edu.kit.tm.telematics.kira`, implemented for [zlink::Connection].
#[zlink::proxy("edu.kit.tm.telematics.kira")]
pub trait NorthboundProxy {
    /// `GetNodeId`.
    async fn get_node_id(&mut self) -> zlink::Result<Result<wire::NodeIdReply, wire::KiraError>>;
    /// `Closest`.
    async fn closest(
        &mut self,
        key: &str,
        n: i64,
    ) -> zlink::Result<Result<wire::ClosestReply, wire::KiraError>>;
    /// `NextHop`.
    async fn next_hop(
        &mut self,
        key: &str,
    ) -> zlink::Result<Result<wire::NextHopReply, wire::KiraError>>;
    /// `GetContact`.
    async fn get_contact(
        &mut self,
        node_id: &str,
    ) -> zlink::Result<Result<wire::GetContactReply, wire::KiraError>>;
    /// `MonitorRoutingTable` with the `more` flag.
    #[zlink(more)]
    async fn monitor_routing_table(
        &mut self,
        initial: bool,
        contacts: bool,
        buckets: bool,
        underlay: bool,
    ) -> zlink::Result<
        impl Stream<Item = zlink::Result<Result<wire::MonitorRoutingTableReply, wire::KiraError>>>,
    >;
    /// `GetRoutingTable`.
    async fn get_routing_table(
        &mut self,
    ) -> zlink::Result<Result<wire::RoutingTableReply, wire::KiraError>>;
    /// `GetUnderlayNeighborTable`.
    async fn get_underlay_neighbor_table(
        &mut self,
        state: Option<wire::UnderlayNeighborState>,
        interface_id: Option<i64>,
    ) -> zlink::Result<Result<wire::UnderlayNeighborTableReply, wire::KiraError>>;
    /// `GetVicinityGraph`.
    async fn get_vicinity_graph(
        &mut self,
    ) -> zlink::Result<Result<wire::VicinityGraphReply, wire::KiraError>>;
    /// `GetNodeInfo`.
    async fn get_node_info(
        &mut self,
    ) -> zlink::Result<Result<wire::NodeInfoReply, wire::KiraError>>;
    /// `KeyRoute`.
    async fn key_route(
        &mut self,
        key: &str,
    ) -> zlink::Result<Result<wire::KeyRouteReply, wire::KiraError>>;
}

/// This node as reported by kirad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// NodeID of this node.
    pub id: NodeId,
    /// IPv6 address of this node.
    pub address: Ipv6Addr,
}

/// This node and how KIRA is configured on it, as reported by kirad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeInfo {
    /// NodeID of this node.
    pub id: NodeId,
    /// IPv6 address (NodeIP) of this node.
    pub address: Ipv6Addr,
    /// Prefix of the NodeIPs.
    pub node_ip_prefix: Ipv6Prefix16,
    /// Prefix of the PathIPs.
    pub path_ip_prefix: Ipv6Prefix16,
    /// Prefix of the KeyIPs.
    pub key_ip_prefix: Ipv6Prefix16,
    /// Whether the node routes packets to KeyIPs (key-based routing).
    pub key_routing: bool,
}

/// An overlay contact of the routing table of kirad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    /// NodeID of the contact.
    pub id: NodeId,
    /// IPv6 address of the contact, reachable via the fast-forwarding tier.
    pub address: Ipv6Addr,
    /// Whether the contact is currently valid (reachable).
    pub valid: bool,
    /// Overlay path to the contact: starts with an underlay neighbor, ends with the contact.
    pub path: Vec<NodeId>,
}

/// Contact notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactEvent {
    /// The contact became valid, or is valid (initial events).
    Valid(Contact),
    /// The contact became invalid.
    Invalid(Contact),
    /// The contact was removed from the routing table.
    Removed(Contact),
    /// The contact `old` was replaced by `new`.
    Replaced {
        /// The replaced contact.
        old: Contact,
        /// The new contact.
        new: Contact,
    },
}

/// Selects the underlay neighbors of [KiraClient::underlay_neighbor_table].
///
/// The default selects all.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UnderlayNeighborFilter {
    /// Only neighbors with the link in this state.
    pub state: Option<wire::UnderlayNeighborState>,
    /// Only neighbors on the interface with this index.
    pub interface_id: Option<u32>,
}

impl UnderlayNeighborFilter {
    /// The neighbors with a link working in both directions.
    pub fn bidirectional() -> Self {
        Self {
            state: Some(wire::UnderlayNeighborState::Bidirectional),
            ..Self::default()
        }
    }
}

/// A notification of [KiraClient::monitor_routing_table].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingTableEvent {
    /// A contact changed ([MonitorSelection::contacts]).
    ///
    /// Initially a [ContactEvent::Valid] for every valid contact, unless
    /// [MonitorSelection::buckets] is selected.
    Contact(ContactEvent),
    /// The routing table with its buckets: the initial state if
    /// [MonitorSelection::buckets] is selected.
    RoutingTable(wire::RoutingTableView),
    /// The bucket with this index changed: a contact in its range was added, removed or
    /// updated (e.g. its path), or its range changed as a bucket was split
    /// ([MonitorSelection::buckets]).
    Bucket(usize),
    /// The underlay neighbor table: initially and after it changed
    /// ([MonitorSelection::underlay]).
    UnderlayNeighborTable(wire::UnderlayNeighborTableView),
}

/// Next overlay hop towards a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextHop {
    /// This node is the closest node to the key (root).
    Local,
    /// Forward to the contact.
    Contact(Contact),
}

/// Errors of a [KiraClient].
#[derive(Debug, Display, Error, From)]
pub enum ClientError {
    /// Connecting failed.
    #[display("connecting to kirad failed: {_0}")]
    Connect(io::Error),
    /// The connection failed, e.g. kirad stopped.
    #[display("connection to kirad failed: {_0}")]
    #[from]
    Connection(zlink::Error),
    /// kirad answered with an error.
    #[display("kirad answered with an error: {_0:?}")]
    Kira(#[error(not(source))] wire::KiraError),
    /// kirad answered with a malformed value.
    #[display("invalid reply from kirad: {_0}")]
    InvalidReply(#[error(not(source))] String),
}

/// Client of the northbound interface of kirad.
#[derive(Debug)]
pub struct KiraClient {
    connection: zlink::Connection<zlink::tokio::unix::Stream>,
}

impl KiraClient {
    /// Connects to kirad at `address` (`unix:PATH` or `unix:@NAME`).
    ///
    /// Must be called within a tokio runtime.
    pub fn connect(address: &str) -> Result<Self, ClientError> {
        let connection = Address::try_from(address)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
            .and_then(Address::connect_varlink)
            .map_err(ClientError::Connect)?;
        Ok(Self { connection })
    }

    /// NodeID and IPv6 address of this node.
    pub async fn node(&mut self) -> Result<Node, ClientError> {
        let reply = self
            .connection
            .get_node_id()
            .await?
            .map_err(ClientError::Kira)?;
        Ok(Node {
            id: parse_node_id(&reply.node_id)?,
            address: parse_address(&reply.address)?,
        })
    }

    /// This node and how KIRA is configured on it.
    pub async fn node_info(&mut self) -> Result<NodeInfo, ClientError> {
        let reply = self
            .connection
            .get_node_info()
            .await?
            .map_err(ClientError::Kira)?;
        Ok(NodeInfo {
            id: parse_node_id(&reply.node_id)?,
            address: parse_address(&reply.address)?,
            node_ip_prefix: parse_prefix(&reply.node_ip_prefix)?,
            path_ip_prefix: parse_prefix(&reply.path_ip_prefix)?,
            key_ip_prefix: parse_prefix(&reply.key_ip_prefix)?,
            key_routing: reply.key_routing,
        })
    }

    /// Up to `n` valid contacts strictly ordered by XOR distance to `key`.
    pub async fn closest(&mut self, key: NodeId, n: usize) -> Result<Vec<Contact>, ClientError> {
        let n = i64::try_from(n).unwrap_or(i64::MAX);
        let reply = self
            .connection
            .closest(&key.to_string(), n)
            .await?
            .map_err(ClientError::Kira)?;
        reply.contacts.into_iter().map(Contact::try_from).collect()
    }

    /// The next overlay hop towards `key`.
    pub async fn next_hop(&mut self, key: NodeId) -> Result<NextHop, ClientError> {
        let reply = self
            .connection
            .next_hop(&key.to_string())
            .await?
            .map_err(ClientError::Kira)?;
        Ok(match reply.next_hop {
            Some(contact) => NextHop::Contact(contact.try_into()?),
            None => NextHop::Local,
        })
    }

    /// Where the forwarding tier routes packets to the KeyIP of `key`.
    pub async fn key_route(&mut self, key: NodeId) -> Result<wire::KeyRouteView, ClientError> {
        let reply = self
            .connection
            .key_route(&key.to_string())
            .await?
            .map_err(ClientError::Kira)?;
        Ok(reply.key_route.0)
    }

    /// The contact with the given NodeID.
    ///
    /// [`None`] if it is unknown.
    pub async fn contact(&mut self, id: NodeId) -> Result<Option<Contact>, ClientError> {
        let reply = self
            .connection
            .get_contact(&id.to_string())
            .await?
            .map_err(ClientError::Kira)?;
        reply.contact.map(Contact::try_from).transpose()
    }

    /// The routing table of kirad with its buckets and contacts.
    pub async fn routing_table(&mut self) -> Result<wire::RoutingTableView, ClientError> {
        let reply = self
            .connection
            .get_routing_table()
            .await?
            .map_err(ClientError::Kira)?;
        Ok(reply.routing_table.0)
    }

    /// The underlay neighbor table of kirad with the state of the links: the neighbors
    /// selected by `filter`.
    pub async fn underlay_neighbor_table(
        &mut self,
        filter: UnderlayNeighborFilter,
    ) -> Result<wire::UnderlayNeighborTableView, ClientError> {
        let reply = self
            .connection
            .get_underlay_neighbor_table(filter.state, filter.interface_id.map(i64::from))
            .await?
            .map_err(ClientError::Kira)?;
        Ok(reply.underlay_neighbor_table.0)
    }

    /// The vicinity graph of kirad: the nodes within the vicinity radius and their links.
    pub async fn vicinity_graph(&mut self) -> Result<wire::VicinityGraphView, ClientError> {
        let reply = self
            .connection
            .get_vicinity_graph()
            .await?
            .map_err(ClientError::Kira)?;
        Ok(reply.vicinity_graph.0)
    }

    /// Subscribes to the changes of the routing state given by `selection`.
    ///
    /// If `initial` is set, the current state is sent first (see [RoutingTableEvent]).
    /// The stream ends with an error once kirad stops or the connection fails.
    ///
    /// __The connection of this client is occupied until it's dropped.__
    pub async fn monitor_routing_table(
        &mut self,
        initial: bool,
        selection: MonitorSelection,
    ) -> Result<impl Stream<Item = Result<RoutingTableEvent, ClientError>> + '_, ClientError> {
        let MonitorSelection {
            contacts,
            buckets,
            underlay,
        } = selection;
        let events = self
            .connection
            .monitor_routing_table(initial, contacts, buckets, underlay)
            .await?;
        Ok(events.map(|reply| match reply {
            Ok(Ok(reply)) => RoutingTableEvent::try_from(reply),
            Ok(Err(e)) => Err(ClientError::Kira(e)),
            Err(e) => Err(ClientError::Connection(e)),
        }))
    }

    /// Subscribes to contact notifications only, as overlay applications need them:
    /// [monitor_routing_table](Self::monitor_routing_table) with
    /// [MonitorSelection::CONTACTS].
    ///
    /// If `initial` is set, a [ContactEvent::Valid] is sent for every currently valid
    /// contact first. The stream ends with an error once kirad stops or the connection
    /// fails.
    ///
    /// __The connection of this client is occupied until it's dropped.__
    pub async fn monitor_contacts(
        &mut self,
        initial: bool,
    ) -> Result<impl Stream<Item = Result<ContactEvent, ClientError>> + '_, ClientError> {
        let events = self
            .monitor_routing_table(initial, MonitorSelection::CONTACTS)
            .await?;
        Ok(events.filter_map(|event| {
            std::future::ready(match event {
                Ok(RoutingTableEvent::Contact(event)) => Some(Ok(event)),
                // not selected
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
        }))
    }
}

fn parse_node_id(value: &str) -> Result<NodeId, ClientError> {
    NodeId::from_str(value).map_err(|_| ClientError::InvalidReply(format!("NodeID `{value}`")))
}

fn parse_address(value: &str) -> Result<Ipv6Addr, ClientError> {
    value
        .parse()
        .map_err(|_| ClientError::InvalidReply(format!("IPv6 address `{value}`")))
}

fn parse_prefix(value: &str) -> Result<Ipv6Prefix16, ClientError> {
    value
        .parse()
        .map_err(|_| ClientError::InvalidReply(format!("IPv6 prefix `{value}`")))
}

impl TryFrom<wire::Contact> for Contact {
    type Error = ClientError;

    fn try_from(contact: wire::Contact) -> Result<Self, Self::Error> {
        Ok(Self {
            id: parse_node_id(&contact.node_id)?,
            address: parse_address(&contact.address)?,
            valid: contact.valid,
            path: contact
                .path
                .iter()
                .map(|id| parse_node_id(id))
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<wire::MonitorRoutingTableReply> for RoutingTableEvent {
    type Error = ClientError;

    fn try_from(reply: wire::MonitorRoutingTableReply) -> Result<Self, Self::Error> {
        Ok(match reply {
            wire::MonitorRoutingTableReply {
                contact: Some(event),
                ..
            } => Self::Contact(event.try_into()?),
            wire::MonitorRoutingTableReply {
                routing_table: Some(view),
                ..
            } => Self::RoutingTable(view.0),
            wire::MonitorRoutingTableReply {
                bucket: Some(index),
                ..
            } => Self::Bucket(index as usize),
            wire::MonitorRoutingTableReply {
                underlay_neighbor_table: Some(view),
                ..
            } => Self::UnderlayNeighborTable(view.0),
            _ => {
                return Err(ClientError::InvalidReply(
                    "notification without content".to_string(),
                ));
            }
        })
    }
}

impl TryFrom<wire::ContactEvent> for ContactEvent {
    type Error = ClientError;

    fn try_from(event: wire::ContactEvent) -> Result<Self, Self::Error> {
        let contact = event.contact.try_into()?;
        Ok(match event.kind {
            wire::ContactEventKind::Valid => Self::Valid(contact),
            wire::ContactEventKind::Invalid => Self::Invalid(contact),
            wire::ContactEventKind::Removed => Self::Removed(contact),
            wire::ContactEventKind::Replaced => {
                let old = event.replaced.ok_or_else(|| {
                    ClientError::InvalidReply("`replaced` event without old contact".to_string())
                })?;
                Self::Replaced {
                    old: old.try_into()?,
                    new: contact,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use futures::TryStreamExt;

    use super::*;

    /// The contact stream ends once kirad closes the connection, e.g. as it stopped.
    #[tokio::test]
    async fn monitor_ends_when_kirad_stops() {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{
                SocketAddr,
                UnixListener,
            },
        };

        use tokio::io::{
            AsyncReadExt,
            AsyncWriteExt,
        };

        let name = format!("kira-dht-test-stops-{}", std::process::id());
        let listener =
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        // fake kirad: answers the call with one event, then stops
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut call = vec![0u8; 4096];
            let _ = stream.read(&mut call).await.unwrap();
            let reply = br#"{"parameters":{"contact":{"kind":"valid","contact":{"node_id":"1","address":"fc00::1","valid":true,"path":["1"]},"replaced":null}},"continues":true}"#;
            stream.write_all(reply).await.unwrap();
            stream.write_all(&[0]).await.unwrap();
            // dropping the stream closes the connection
        });

        let mut client = KiraClient::connect(&format!("unix:@{name}")).unwrap();
        let mut events = pin!(client.monitor_contacts(true).await.unwrap());
        let first = events.try_next().await.unwrap().unwrap();
        assert!(matches!(first, ContactEvent::Valid(_)));
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), events.next())
            .await
            .expect("stream doesn't end after kirad closed the connection");
        assert!(!matches!(end, Some(Ok(_))), "{end:?}");
    }

    #[test]
    fn connect_fails_without_kirad() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _rt = rt.enter();
        assert!(matches!(
            KiraClient::connect("unix:@kira-dht-test-nobody-listens"),
            Err(ClientError::Connect(_))
        ));
        assert!(matches!(
            KiraClient::connect("tcp:[::1]:1"),
            Err(ClientError::Connect(_))
        ));
    }
}
