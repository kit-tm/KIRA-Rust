//! [Varlink](https://varlink.org) service exposing the
//! [northbound interface](kira_r2kad::use_cases::northbound) of R²/KAD to overlay
//! applications such as the DHT module.
//!
//! The service implements the interface [`edu.kit.tm.telematics.kira`](INTERFACE)
//! (see [IDL] for its definition) using [zlink]. The bindings of the interface are
//! shared with its clients in [kira_northbound] and re-exported here.
//!
//! # Threading
//!
//! The service runs on a single dedicated thread with its own single-threaded [tokio]
//! runtime, as the server of [zlink] can't be spawned on a multi-threaded runtime.
//! All connections are served concurrently by this thread: a client waiting for
//! contact notifications (`MonitorRoutingTable` with `more`) only occupies a pending stream
//! and doesn't block other clients.
//! Requests are forwarded to the R²/KAD instance via a [NorthboundSender].
//!
//! # Example
//!
//! ```sh
//! varlinkctl call unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.Closest '{"key": "0123456789abcdef0123456789ab", "n": 3}'
//! varlinkctl call --more --timeout=infinity unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.MonitorRoutingTable '{"initial": true}'
//! ```

use std::{
    io,
    str::FromStr,
    thread::JoinHandle,
};

use futures::{
    Stream,
    StreamExt,
    stream,
};
#[doc(no_inline)]
pub use kira_northbound::{
    Address,
    AddressParseErr,
    ClosestReply,
    Contact,
    ContactEvent,
    ContactEventKind,
    DEFAULT_ADDRESS,
    GetContactReply,
    IDL,
    INTERFACE,
    KeyRouteReply,
    KiraError,
    MonitorRoutingTableReply,
    NextHopReply,
    NodeIdReply,
    NodeInfoReply,
    RoutingTableReply,
    UnderlayNeighborState,
    UnderlayNeighborTableReply,
    VicinityGraphReply,
    View,
};
use kira_r2kad::{
    domain::{
        IpPrefixes,
        NodeId,
    },
    use_cases::northbound::{
        MonitorEvent,
        MonitorSelection,
        NextHop,
        NorthboundRequest,
        OverlayContact,
        OverlayContactEvent,
        Responder,
    },
};
use tokio::sync::mpsc;
use zlink::Reply;

/// Buffer size of the channel forwarding requests to R²/KAD.
const REQUEST_BUFFER: usize = 16;

/// Sender of [NorthboundRequest]s to the R²/KAD instance.
pub type NorthboundSender = mpsc::Sender<NorthboundRequest>;
/// Receiver of [NorthboundRequest]s used by the R²/KAD instance.
pub type NorthboundReceiver = mpsc::Receiver<NorthboundRequest>;

/// Creates the channel connecting the varlink service with R²/KAD.
pub fn channel() -> (NorthboundSender, NorthboundReceiver) {
    mpsc::channel(REQUEST_BUFFER)
}

/// Configuration of the varlink service.
#[derive(Debug, Clone)]
pub struct VarlinkConfig {
    /// Varlink address: `unix:PATH` (e.g. `unix:/run/edu.kit.tm.telematics.kira`) or an
    /// abstract unix socket `unix:@NAME` (Linux only, separate per network namespace).
    pub address: String,
    /// IPv6 prefixes used for NodeIDs and PathIDs of KIRA.
    pub ip_prefixes: IpPrefixes,
    /// Whether the node routes packets to KeyIPs (key-based routing), as reported by
    /// `GetNodeInfo`.
    pub key_routing: bool,
}

impl Default for VarlinkConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS.to_string(),
            ip_prefixes: Default::default(),
            key_routing: true,
        }
    }
}

/// Spawns the varlink service on a dedicated thread.
///
/// The listener is bound before this function returns, so clients can connect right
/// away. The thread runs until the listener fails.
///
/// Returns an [AddrInUse](io::ErrorKind::AddrInUse) error if a varlink service
/// already answers on the configured address (see [Address::ensure_unused]).
pub fn spawn(config: VarlinkConfig, requests: NorthboundSender) -> io::Result<JoinHandle<()>> {
    Address::try_from(config.address.as_str())
        .map_err(io::Error::other)?
        .ensure_unused()?;

    // The runtime is created and dropped on the service thread: dropping a runtime
    // within an asynchronous context (e.g. the caller's) panics.
    let (bound, bound_result) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("KIRA varlink".to_string())
        .spawn(move || {
            let started = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .and_then(|runtime| {
                    let listener = {
                        let _runtime = runtime.enter();
                        let address = Address::try_from(config.address.as_str()).map_err(io::Error::other)?;
                        address.bind()?
                    };
                    Ok((runtime, listener))
                });
            let (runtime, listener) = match started {
                Ok(started) => {
                    let _ = bound.send(Ok(()));
                    started
                }
                Err(e) => {
                    let _ = bound.send(Err(e));
                    return;
                }
            };

            log::info!(target: "varlink", "Serving varlink service {INTERFACE} on {}", config.address);
            let service = service::KIRAVarlinkService::new(requests, config.ip_prefixes, config.key_routing);
            if let Err(e) = runtime.block_on(zlink::Server::new(listener, service).run()) {
                log::error!(target: "varlink", "Varlink service on {} failed: {e}", config.address);
            }
        })?;

    match bound_result.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::other(
            "varlink service thread exited unexpectedly",
        )),
    }
}

mod service {
    // `zlink::interface` generates undocumented public items.
    #![allow(missing_docs)]

    use super::*;

    /// The varlink service: [KIRAVarlink] plus `org.varlink.service`.
    #[derive(zlink::Service)]
    #[zlink(
        vendor = "Karlsruhe Institute of Technology (KIT)",
        product = "kirad",
        version = env!("CARGO_PKG_VERSION"),
        url = env!("CARGO_PKG_HOMEPAGE")
    )]
    pub(super) struct KIRAVarlinkService(KIRAVarlink);

    /// Implementation of the varlink interface forwarding requests to R²/KAD.
    struct KIRAVarlink {
        requests: NorthboundSender,
        ip_prefixes: IpPrefixes,
        key_routing: bool,
    }

    impl KIRAVarlinkService {
        pub(super) fn new(
            requests: NorthboundSender,
            ip_prefixes: IpPrefixes,
            key_routing: bool,
        ) -> Self {
            Self(KIRAVarlink {
                requests,
                ip_prefixes,
                key_routing,
            })
        }
    }

    /// Parses a [NodeId] given as hexadecimal string.
    pub(super) fn parse_node_id(value: &str) -> Result<NodeId, KiraError> {
        NodeId::from_str(value).map_err(|_| KiraError::InvalidNodeId {
            node_id: value.to_string(),
        })
    }

    fn wire_contact(ip_prefixes: &IpPrefixes, contact: OverlayContact) -> Contact {
        Contact {
            node_id: contact.id.to_string(),
            address: ip_prefixes.node_ip(&contact.id).to_string(),
            valid: contact.valid,
            path: contact.path.iter().map(NodeId::to_string).collect(),
        }
    }

    fn wire_contact_event(ip_prefixes: &IpPrefixes, event: OverlayContactEvent) -> ContactEvent {
        let (kind, contact, replaced) = match event {
            OverlayContactEvent::Valid(contact) => (ContactEventKind::Valid, contact, None),
            OverlayContactEvent::Invalid(contact) => (ContactEventKind::Invalid, contact, None),
            OverlayContactEvent::Removed(contact) => (ContactEventKind::Removed, contact, None),
            OverlayContactEvent::Replaced { old, new } => (
                ContactEventKind::Replaced,
                new,
                Some(wire_contact(ip_prefixes, old)),
            ),
        };
        ContactEvent {
            kind,
            contact: wire_contact(ip_prefixes, contact),
            replaced,
        }
    }

    fn wire_monitor_event(
        ip_prefixes: &IpPrefixes,
        event: MonitorEvent,
    ) -> MonitorRoutingTableReply {
        let mut reply = MonitorRoutingTableReply::default();
        match event {
            MonitorEvent::Contact(event) => {
                reply.contact = Some(wire_contact_event(ip_prefixes, event));
            }
            MonitorEvent::RoutingTable(view) => reply.routing_table = Some(View(view)),
            // the index of a bucket is less than the bits of a NodeId
            MonitorEvent::Bucket(index) => reply.bucket = Some(index as u32),
            MonitorEvent::UnderlayNeighborTable(view) => {
                reply.underlay_neighbor_table = Some(View(view));
            }
        }
        reply
    }

    impl KIRAVarlink {
        /// Sends a request to R²/KAD and waits for its answer.
        async fn query<T>(
            &self,
            request: impl FnOnce(Responder<T>) -> NorthboundRequest,
        ) -> Result<T, KiraError> {
            let (responder, mut response) = mpsc::unbounded_channel();
            self.requests
                .send(request(responder))
                .await
                .map_err(|_| KiraError::Unavailable)?;
            // the responder is dropped if R²/KAD drops the request
            response.recv().await.ok_or(KiraError::Unavailable)
        }
    }

    #[zlink::interface(
        "edu.kit.tm.telematics.kira",
        types = [Contact, ContactEventKind, ContactEvent, UnderlayNeighborState]
    )]
    impl KIRAVarlink {
        /// NodeID and IPv6 address of this node.
        async fn get_node_id(&self) -> Result<NodeIdReply, KiraError> {
            let node_id = self.query(NorthboundRequest::NodeId).await?;
            Ok(NodeIdReply {
                node_id: node_id.to_string(),
                address: self.ip_prefixes.node_ip(&node_id).to_string(),
            })
        }

        /// Up to `n` valid contacts strictly ordered by XOR distance to `key`.
        /// This node itself is never part of the result.
        async fn closest(&self, key: String, n: i64) -> Result<ClosestReply, KiraError> {
            let key = parse_node_id(&key)?;
            let n = usize::try_from(n).map_err(|_| KiraError::InvalidArgument {
                argument: "n".to_string(),
            })?;
            let contacts = self
                .query(|responder| NorthboundRequest::Closest { key, n, responder })
                .await?;
            Ok(ClosestReply {
                contacts: contacts
                    .into_iter()
                    .map(|c| wire_contact(&self.ip_prefixes, c))
                    .collect(),
            })
        }

        /// The next overlay hop towards `key`.
        /// `next_hop` is null if this node is the closest node to `key` (root).
        async fn next_hop(&self, key: String) -> Result<NextHopReply, KiraError> {
            let key = parse_node_id(&key)?;
            let next_hop = match self
                .query(|responder| NorthboundRequest::NextHop { key, responder })
                .await?
            {
                NextHop::Local => None,
                NextHop::Contact(contact) => Some(wire_contact(&self.ip_prefixes, contact)),
            };
            Ok(NextHopReply { next_hop })
        }

        /// The contact with the given NodeID; null if it is unknown.
        async fn get_contact(&self, node_id: String) -> Result<GetContactReply, KiraError> {
            let id = parse_node_id(&node_id)?;
            let contact = self
                .query(|responder| NorthboundRequest::Contact { id, responder })
                .await?;
            Ok(GetContactReply {
                contact: contact.map(|c| wire_contact(&self.ip_prefixes, c)),
            })
        }

        /// Subscribe to contact notifications. Must be called with `more`.
        /// If `initial` is set, a `valid` event is sent for every currently valid contact first.
        //
        // The returned stream is polled by the server together with all other connections,
        // so an open subscription doesn't block anything. It ends with `Unavailable` once
        // R²/KAD stops; a disconnected client is noticed on the next notification, which
        // drops the stream and thereby the subscription.
        #[zlink(more)]
        async fn monitor_routing_table(
            &self,
            more: bool,
            initial: bool,
            contacts: bool,
            buckets: bool,
            underlay: bool,
        ) -> impl Stream<Item = Result<Reply<MonitorRoutingTableReply>, KiraError>> + Unpin
        {
            if !more {
                return stream::iter([Err(KiraError::ExpectedMore)]).boxed();
            }
            let (subscriber, mut events) = mpsc::unbounded_channel();
            let request = NorthboundRequest::MonitorRoutingTable {
                initial,
                selection: MonitorSelection {
                    contacts,
                    buckets,
                    underlay,
                },
                subscriber,
            };
            if self.requests.send(request).await.is_err() {
                return stream::iter([Err(KiraError::Unavailable)]).boxed();
            }

            let ip_prefixes = self.ip_prefixes;
            stream::poll_fn(move |cx| events.poll_recv(cx))
                .map(move |event| {
                    let reply = wire_monitor_event(&ip_prefixes, event);
                    Ok(Reply::new(Some(reply)).set_continues(Some(true)))
                })
                // R²/KAD drops the subscriber once it stops
                .chain(stream::iter([Err(KiraError::Unavailable)]))
                .boxed()
        }

        /// The routing table of this node with its buckets and contacts, for diagnostics.
        /// Laid out as `routing_table` of the control socket of kirad (RoutingTableView of kira-r2kad).
        async fn get_routing_table(&self) -> Result<RoutingTableReply, KiraError> {
            let view = self.query(NorthboundRequest::RoutingTable).await?;
            Ok(RoutingTableReply {
                routing_table: View(view),
            })
        }

        /// The underlay neighbor table of this node with the state of the links, for diagnostics.
        /// Laid out as UnderlayNeighborTableView of kira-r2kad.
        async fn get_underlay_neighbor_table(
            &self,
            state: Option<UnderlayNeighborState>,
            interface_id: Option<i64>,
        ) -> Result<UnderlayNeighborTableReply, KiraError> {
            let interface_id = interface_id.map(u32::try_from).transpose().map_err(|_| {
                KiraError::InvalidArgument {
                    argument: "interface_id".to_string(),
                }
            })?;
            let mut view = self.query(NorthboundRequest::UnderlayNeighborTable).await?;
            view.neighbors.retain(|neighbor| {
                state.is_none_or(|state| state.matches(neighbor))
                    && interface_id.is_none_or(|id| id == neighbor.interface_id)
            });
            Ok(UnderlayNeighborTableReply {
                underlay_neighbor_table: View(view),
            })
        }

        /// The vicinity graph of this node: the nodes within the vicinity radius and their links.
        /// For diagnostics. Laid out as VicinityGraphView of kira-r2kad.
        async fn get_vicinity_graph(&self) -> Result<VicinityGraphReply, KiraError> {
            let view = self.query(NorthboundRequest::VicinityGraph).await?;
            Ok(VicinityGraphReply {
                vicinity_graph: View(view),
            })
        }

        /// This node and how KIRA is configured on it, e.g. for applications addressing nodes and keys
        /// by their IPv6 addresses: the /16 prefixes of the NodeIPs, PathIPs and KeyIPs (e.g.
        /// `fc00::/16`), and whether the node routes packets to KeyIPs (key-based routing).
        async fn get_node_info(&self) -> Result<NodeInfoReply, KiraError> {
            let node_id = self.query(NorthboundRequest::NodeId).await?;
            Ok(NodeInfoReply {
                node_id: node_id.to_string(),
                address: self.ip_prefixes.node_ip(&node_id).to_string(),
                node_ip_prefix: self.ip_prefixes.node_ip_prefix().to_string(),
                path_ip_prefix: self.ip_prefixes.path_ip_prefix().to_string(),
                key_ip_prefix: self.ip_prefixes.key_ip_prefix().to_string(),
                key_routing: self.key_routing,
            })
        }

        /// Where the forwarding tier of this node routes packets to the KeyIP of `key`
        /// (key-based routing): delivered locally, forwarded via a contact, or dropped as
        /// unroutable. Unlike NextHop, which answers from the routing table of the overlay, this
        /// is the route installed in the data plane.
        /// Laid out as KeyRouteView of kira-r2kad.
        async fn key_route(&self, key: String) -> Result<KeyRouteReply, KiraError> {
            let key = parse_node_id(&key)?;
            let view = self
                .query(|responder| NorthboundRequest::KeyRoute { key, responder })
                .await?;
            Ok(KeyRouteReply {
                key_route: View(view),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::TryStreamExt;
    use kira_northbound::client::{
        self,
        KiraClient,
        NorthboundProxy as _,
        RoutingTableEvent,
        UnderlayNeighborFilter,
    };
    use kira_r2kad::domain::{
        KeySubnet,
        control::{
            BucketView,
            ContactView,
            KeyRouteView,
            RoutingTableView,
            UnderlayNeighborStateView,
            UnderlayNeighborTableView,
            UnderlayNeighborView,
            VicinityGraphView,
            VicinityNodeView,
        },
    };
    use zlink::varlink_service::Proxy as _;

    use super::{
        service::parse_node_id,
        *,
    };

    /// Calls the client doesn't make.
    #[zlink::proxy("edu.kit.tm.telematics.kira")]
    trait TestProxy {
        /// `MonitorRoutingTable` without the `more` flag.
        #[zlink(rename = "MonitorRoutingTable")]
        async fn monitor_routing_table_once(
            &mut self,
            initial: bool,
            contacts: bool,
            buckets: bool,
            underlay: bool,
        ) -> zlink::Result<Result<MonitorRoutingTableReply, KiraError>>;
    }

    /// The routing table the fake R²/KAD answers with.
    fn routing_table() -> RoutingTableView {
        RoutingTableView {
            root: NodeId::with_lsb(0x10),
            bucket_size: 3,
            buckets: vec![BucketView {
                index: 0,
                ranges: vec![],
                full: false,
                contacts: vec![ContactView {
                    id: NodeId::with_lsb(1),
                    valid: true,
                    uln: true,
                    path: vec![NodeId::with_lsb(1)],
                }],
            }],
            protected: vec![],
        }
    }

    /// The underlay neighbor table the fake R²/KAD answers with.
    fn underlay_neighbor_table() -> UnderlayNeighborTableView {
        UnderlayNeighborTableView {
            state_seq_nr: 2,
            neighbors: vec![
                UnderlayNeighborView {
                    id: NodeId::with_lsb(1),
                    interface_id: 3,
                    connection_id: 0,
                    state: UnderlayNeighborStateView::Bidirectional,
                },
                UnderlayNeighborView {
                    id: NodeId::with_lsb(2),
                    interface_id: 4,
                    connection_id: 0,
                    state: UnderlayNeighborStateView::Tentative,
                },
            ],
        }
    }

    /// The vicinity graph the fake R²/KAD answers with: the root linked to one node.
    fn vicinity_graph() -> VicinityGraphView {
        let node = |id: u8, distance, neighbor: u8| VicinityNodeView {
            id: NodeId::with_lsb(id),
            distance: Some(distance),
            observed_ssn: (distance > 0).then_some(3),
            synced_ssn: None,
            neighbors: vec![NodeId::with_lsb(neighbor)],
        };
        VicinityGraphView {
            root: NodeId::with_lsb(0x10),
            nodes: vec![node(1, 1, 0x10), node(0x10, 0, 1)],
        }
    }

    fn contact(lsb: u8) -> OverlayContact {
        OverlayContact {
            id: NodeId::with_lsb(lsb),
            valid: true,
            path: vec![NodeId::with_lsb(lsb)],
        }
    }

    /// Fake R²/KAD answering requests. Subscribers are kept until `monitor_ends` fires.
    fn fake_r2kad(mut receiver: NorthboundReceiver, monitor_events: Vec<OverlayContactEvent>) {
        tokio::spawn(async move {
            let mut subscribers = Vec::new();
            while let Some(request) = receiver.recv().await {
                match request {
                    NorthboundRequest::NodeId(responder) => {
                        responder.send(NodeId::with_lsb(0x10)).unwrap();
                    }
                    NorthboundRequest::Closest { key, n, responder } => {
                        assert_eq!(key, NodeId::with_lsb(0x07));
                        responder
                            .send([contact(1), contact(2)].into_iter().take(n).collect())
                            .unwrap();
                    }
                    NorthboundRequest::NextHop { key, responder } => {
                        let next_hop = if key == NodeId::with_lsb(1) {
                            NextHop::Contact(contact(1))
                        } else {
                            NextHop::Local
                        };
                        responder.send(next_hop).unwrap();
                    }
                    NorthboundRequest::Contact { id, responder } => {
                        // every contact but 0xff is known
                        let lsb = id.to_be_bytes()[13];
                        responder.send((lsb != 0xff).then(|| contact(lsb))).unwrap();
                    }
                    NorthboundRequest::MonitorRoutingTable {
                        initial,
                        selection,
                        subscriber,
                    } => {
                        assert!(initial);
                        if selection.buckets {
                            let table = MonitorEvent::RoutingTable(routing_table());
                            subscriber.send(table).unwrap();
                        }
                        if selection.underlay {
                            let table = underlay_neighbor_table();
                            let table = MonitorEvent::UnderlayNeighborTable(table);
                            subscriber.send(table).unwrap();
                        }
                        if selection.contacts {
                            for event in &monitor_events {
                                subscriber
                                    .send(MonitorEvent::Contact(event.clone()))
                                    .unwrap();
                            }
                        }
                        if selection.buckets {
                            subscriber.send(MonitorEvent::Bucket(3)).unwrap();
                        }
                        subscribers.push(subscriber);
                    }
                    NorthboundRequest::RoutingTable(responder) => {
                        responder.send(routing_table()).unwrap();
                    }
                    NorthboundRequest::UnderlayNeighborTable(responder) => {
                        responder.send(underlay_neighbor_table()).unwrap();
                    }
                    NorthboundRequest::VicinityGraph(responder) => {
                        responder.send(vicinity_graph()).unwrap();
                    }
                    NorthboundRequest::KeyRoute { key, responder } => {
                        // keys below 0x10 are routed via contact 1, the others are local
                        let route = if key < NodeId::with_lsb(0x10) {
                            KeyRouteView::Via {
                                subnet: KeySubnet::new(NodeId::ZERO, 108).into(),
                                contact: NodeId::with_lsb(1),
                            }
                        } else {
                            KeyRouteView::Unroutable
                        };
                        responder.send(route).unwrap();
                    }
                }
            }
            // R²/KAD stopped: dropping the subscribers ends the streams
        });
    }

    /// Spawns the service on a unique abstract socket.
    fn spawn_service(name: &str, sender: NorthboundSender) -> String {
        let address = format!("unix:@kira-varlink-test-{name}-{}", std::process::id());
        spawn(
            VarlinkConfig {
                address: address.clone(),
                ..Default::default()
            },
            sender,
        )
        .unwrap();
        address
    }

    fn connect(address: &str) -> zlink::Connection<zlink::tokio::unix::Stream> {
        Address::try_from(address)
            .unwrap()
            .connect_varlink()
            .unwrap()
    }

    #[test]
    fn parse_node_ids() {
        assert_eq!(
            parse_node_id("0000000000000000000000000001"),
            Ok(NodeId::with_lsb(1))
        );
        assert_eq!(parse_node_id("ff"), Ok(NodeId::with_lsb(0xff)));
        assert!(parse_node_id("").is_err());
        assert!(parse_node_id("xyz").is_err());
        // longer than a NodeId
        assert!(parse_node_id("10000000000000000000000000000").is_err());
    }

    /// The interface description generated from the Rust types matches the IDL file.
    #[tokio::test]
    async fn interface_description_matches_idl() {
        let (sender, _receiver) = channel();
        let address = spawn_service("idl", sender);
        let mut conn = connect(&address);

        let description = conn
            .get_interface_description(INTERFACE.try_into().unwrap())
            .await
            .unwrap()
            .unwrap();
        let raw = description.as_raw().unwrap();
        assert!(
            raw.contains("# [Supports 'more' flag]\nmethod MonitorRoutingTable("),
            "{raw}"
        );

        // Everything but the comment of the interface itself, which zlink doesn't generate.
        let generated = description.parse().unwrap();
        let expected = zlink::idl::Interface::try_from(IDL).unwrap();
        assert_eq!(generated.name(), expected.name());
        assert_eq!(
            generated.custom_types().collect::<Vec<_>>(),
            expected.custom_types().collect::<Vec<_>>(),
            "generated:\n{raw}"
        );
        assert_eq!(
            generated.methods().collect::<Vec<_>>(),
            expected.methods().collect::<Vec<_>>(),
            "generated:\n{raw}"
        );
        assert_eq!(
            generated.errors().collect::<Vec<_>>(),
            expected.errors().collect::<Vec<_>>(),
            "generated:\n{raw}"
        );
    }

    #[tokio::test]
    async fn service_end_to_end() {
        let (sender, receiver) = channel();
        fake_r2kad(
            receiver,
            vec![
                OverlayContactEvent::Valid(contact(1)),
                OverlayContactEvent::Removed(contact(1)),
            ],
        );
        let address = spawn_service("e2e", sender);
        let mut conn = connect(&address);

        let node = conn.get_node_id().await.unwrap().unwrap();
        assert_eq!(node.node_id, NodeId::with_lsb(0x10).to_string());
        assert_eq!(node.address, "fc00::10");

        let closest = conn.closest("7", 1).await.unwrap().unwrap().contacts;
        assert_eq!(closest.len(), 1);
        assert_eq!(closest[0].node_id, NodeId::with_lsb(1).to_string());

        assert_eq!(
            conn.closest("7", -1).await.unwrap(),
            Err(KiraError::InvalidArgument {
                argument: "n".to_string()
            })
        );
        assert_eq!(
            conn.closest("no-hex", 1).await.unwrap(),
            Err(KiraError::InvalidNodeId {
                node_id: "no-hex".to_string()
            })
        );

        assert_eq!(conn.next_hop("7").await.unwrap().unwrap().next_hop, None);

        let reply = conn.get_routing_table().await.unwrap().unwrap();
        assert_eq!(reply.routing_table.0, routing_table());

        // the view as JSON object
        let reply = conn
            .get_underlay_neighbor_table(Some(UnderlayNeighborState::Bidirectional), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            serde_json::json!({"underlay_neighbor_table": {
                "state_seq_nr": 2,
                "neighbors": [{
                    "id": NodeId::with_lsb(1).to_string(),
                    "interface_id": 3,
                    "connection_id": 0,
                    "state": "bidirectional",
                }],
            }})
        );
        assert_eq!(
            conn.get_underlay_neighbor_table(None, Some(-1))
                .await
                .unwrap(),
            Err(KiraError::InvalidArgument {
                argument: "interface_id".to_string()
            })
        );
        assert_eq!(
            conn.get_contact("2")
                .await
                .unwrap()
                .unwrap()
                .contact
                .map(|c| c.node_id),
            Some(NodeId::with_lsb(2).to_string())
        );

        assert_eq!(
            conn.monitor_routing_table_once(true, true, false, false)
                .await
                .unwrap(),
            Err(KiraError::ExpectedMore)
        );

        let events: Vec<_> = conn
            .monitor_routing_table(true, true, false, false)
            .await
            .unwrap()
            .take(2)
            .map(|reply| reply.unwrap().unwrap().contact.unwrap().kind)
            .collect()
            .await;
        assert_eq!(events, [ContactEventKind::Valid, ContactEventKind::Removed]);
    }

    /// The client of kira-northbound against the service.
    #[tokio::test]
    async fn client_end_to_end() {
        let (sender, receiver) = channel();
        fake_r2kad(
            receiver,
            vec![
                OverlayContactEvent::Valid(contact(1)),
                OverlayContactEvent::Replaced {
                    old: contact(1),
                    new: contact(2),
                },
            ],
        );
        let address = spawn_service("client", sender);
        let client_contact = |lsb: u8| client::Contact {
            id: NodeId::with_lsb(lsb),
            address: format!("fc00::{lsb:x}").parse().unwrap(),
            valid: true,
            path: vec![NodeId::with_lsb(lsb)],
        };

        let mut client = KiraClient::connect(&address).unwrap();
        let info = client.node_info().await.unwrap();
        assert_eq!(info.id, NodeId::with_lsb(0x10));
        assert_eq!(
            info.address,
            "fc00::10".parse::<std::net::Ipv6Addr>().unwrap()
        );
        assert_eq!(info.key_ip_prefix.to_string(), "fcbb::/16");
        assert!(info.key_routing);
        assert_eq!(
            client.node().await.unwrap(),
            client::Node {
                id: NodeId::with_lsb(0x10),
                address: "fc00::10".parse().unwrap(),
            }
        );
        assert_eq!(
            client.closest(NodeId::with_lsb(7), 1).await.unwrap(),
            [client_contact(1)]
        );
        assert_eq!(
            client.next_hop(NodeId::with_lsb(7)).await.unwrap(),
            client::NextHop::Local
        );
        assert_eq!(
            client.next_hop(NodeId::with_lsb(1)).await.unwrap(),
            client::NextHop::Contact(client_contact(1))
        );
        assert_eq!(
            client.contact(NodeId::with_lsb(2)).await.unwrap(),
            Some(client_contact(2))
        );
        assert_eq!(client.contact(NodeId::with_lsb(0xff)).await.unwrap(), None);
        assert_eq!(client.routing_table().await.unwrap(), routing_table());
        assert_eq!(
            client
                .underlay_neighbor_table(UnderlayNeighborFilter::default())
                .await
                .unwrap(),
            underlay_neighbor_table()
        );
        let on_interface = client
            .underlay_neighbor_table(UnderlayNeighborFilter {
                interface_id: Some(4),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(on_interface.state_seq_nr, 2);
        assert_eq!(
            on_interface.neighbors,
            underlay_neighbor_table().neighbors[1..]
        );
        let bidirectional = client
            .underlay_neighbor_table(UnderlayNeighborFilter::bidirectional())
            .await
            .unwrap();
        assert_eq!(
            bidirectional.neighbors,
            underlay_neighbor_table().neighbors[..1]
        );
        assert_eq!(client.vicinity_graph().await.unwrap(), vicinity_graph());
        assert_eq!(
            client.key_route(NodeId::with_lsb(0x20)).await.unwrap(),
            KeyRouteView::Unroutable
        );
        let route = client.key_route(NodeId::with_lsb(7)).await.unwrap();
        assert_eq!(
            serde_json::to_value(route).unwrap(),
            serde_json::json!({
                "target": "via",
                "subnet": {"prefix": NodeId::ZERO.to_string(), "length": 108},
                "contact": NodeId::with_lsb(1).to_string(),
            })
        );

        let mut monitor = KiraClient::connect(&address).unwrap();
        let mut events = std::pin::pin!(monitor.monitor_contacts(true).await.unwrap());
        assert_eq!(
            events.try_next().await.unwrap(),
            Some(client::ContactEvent::Valid(client_contact(1)))
        );
        assert_eq!(
            events.try_next().await.unwrap(),
            Some(client::ContactEvent::Replaced {
                old: client_contact(1),
                new: client_contact(2),
            })
        );

        // the first client still works while the other one monitors
        assert_eq!(client.node().await.unwrap().id, NodeId::with_lsb(0x10));

        let mut monitor = KiraClient::connect(&address).unwrap();
        let events: Vec<_> = monitor
            .monitor_routing_table(true, MonitorSelection::ALL)
            .await
            .unwrap()
            .take(5)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(
            events,
            [
                RoutingTableEvent::RoutingTable(routing_table()),
                RoutingTableEvent::UnderlayNeighborTable(underlay_neighbor_table()),
                RoutingTableEvent::Contact(client::ContactEvent::Valid(client_contact(1))),
                RoutingTableEvent::Contact(client::ContactEvent::Replaced {
                    old: client_contact(1),
                    new: client_contact(2),
                }),
                RoutingTableEvent::Bucket(3),
            ]
        );
    }

    /// Open `MonitorRoutingTable` streams don't block other clients.
    #[tokio::test]
    async fn monitors_dont_block() {
        const MONITORS: usize = 100;

        let (sender, receiver) = channel();
        fake_r2kad(receiver, vec![OverlayContactEvent::Valid(contact(1))]);
        let address = spawn_service("monitors", sender);

        let mut monitors = Vec::new();
        for _ in 0..MONITORS {
            let mut conn = connect(&address);
            let first = {
                let monitor = conn.monitor_routing_table(true, true, false, false);
                let mut stream = std::pin::pin!(monitor.await.unwrap());
                stream.try_next().await.unwrap().unwrap().unwrap()
            };
            assert_eq!(first.contact.unwrap().kind, ContactEventKind::Valid);
            // keep the connection (and thereby the subscription) open
            monitors.push(conn);
        }

        let mut conn = connect(&address);
        let node = tokio::time::timeout(Duration::from_secs(5), conn.get_node_id())
            .await
            .expect("GetNodeId blocked by open MonitorRoutingTable streams")
            .unwrap()
            .unwrap();
        assert_eq!(node.node_id, NodeId::with_lsb(0x10).to_string());
    }

    #[test]
    fn refuses_live_address() {
        let (sender, _receiver) = channel();
        let address = spawn_service("live", sender.clone());
        let error = spawn(
            VarlinkConfig {
                address,
                ..Default::default()
            },
            sender,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }
}
