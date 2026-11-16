//! [Varlink](https://varlink.org) service exposing the
//! [northbound interface](kira_r2kad::use_cases::northbound) of R²/KAD to overlay
//! applications such as the DHT module.
//!
//! The service implements the interface [`edu.kit.tm.telematics.kira`](INTERFACE)
//! (see `edu.kit.tm.telematics.kira.varlink` for its definition) using [zlink].
//!
//! # Threading
//!
//! The service runs on a single dedicated thread with its own single-threaded [tokio]
//! runtime, as the server of [zlink] can't be spawned on a multi-threaded runtime.
//! All connections are served concurrently by this thread: a client waiting for
//! contact notifications (`MonitorContacts` with `more`) only occupies a pending stream
//! and doesn't block other clients.
//! Requests are forwarded to the R²/KAD instance via a [NorthboundSender].
//!
//! # Example
//!
//! ```sh
//! varlinkctl call unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.Closest '{"key": "0123456789abcdef0123456789ab", "n": 3}'
//! varlinkctl call --more --timeout=infinity unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.MonitorContacts '{"initial": true}'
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
use kira_r2kad::{
    domain::{
        IpPrefixes,
        NodeId,
    },
    use_cases::northbound::{
        NextHop,
        NorthboundRequest,
        OverlayContact,
        OverlayContactEvent,
        Responder,
    },
};
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::mpsc;
use zlink::{
    Reply,
    introspect,
};

mod address;
pub use address::{
    Address,
    AddressParseErr,
};

/// Name of the varlink interface.
pub const INTERFACE: &str = "edu.kit.tm.telematics.kira";

/// Default address the service listens on.
pub const DEFAULT_ADDRESS: &str = "unix:/run/edu.kit.tm.telematics.kira";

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
}

impl Default for VarlinkConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS.to_string(),
            ip_prefixes: Default::default(),
        }
    }
}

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

/// Reply of `MonitorContacts`, one per notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct MonitorContactsReply {
    pub event: ContactEvent,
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

/// Spawns the varlink service on a dedicated thread.
///
/// The listener is bound before this function returns, so clients can connect right
/// away. The thread runs until the listener fails.
///
/// Returns an [AddrInUse](io::ErrorKind::AddrInUse) error if a varlink service
/// already answers on the configured address (see [ensure_address_unused]).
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
            let service = service::KIRAVarlinkService::new(requests, config.ip_prefixes);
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
    }

    impl KIRAVarlinkService {
        pub(super) fn new(requests: NorthboundSender, ip_prefixes: IpPrefixes) -> Self {
            Self(KIRAVarlink {
                requests,
                ip_prefixes,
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
        types = [Contact, ContactEventKind, ContactEvent]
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
        async fn monitor_contacts(
            &self,
            more: bool,
            initial: bool,
        ) -> impl Stream<Item = Result<Reply<MonitorContactsReply>, KiraError>> + Unpin {
            if !more {
                return stream::iter([Err(KiraError::ExpectedMore)]).boxed();
            }
            let (subscriber, mut events) = mpsc::unbounded_channel();
            let request = NorthboundRequest::MonitorContacts {
                initial,
                subscriber,
            };
            if self.requests.send(request).await.is_err() {
                return stream::iter([Err(KiraError::Unavailable)]).boxed();
            }

            let ip_prefixes = self.ip_prefixes;
            stream::poll_fn(move |cx| events.poll_recv(cx))
                .map(move |event| {
                    let event = wire_contact_event(&ip_prefixes, event);
                    Ok(Reply::new(Some(MonitorContactsReply { event })).set_continues(Some(true)))
                })
                // R²/KAD drops the subscriber once it stops
                .chain(stream::iter([Err(KiraError::Unavailable)]))
                .boxed()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::TryStreamExt;
    use zlink::varlink_service::Proxy as _;

    use super::{
        service::parse_node_id,
        *,
    };

    #[zlink::proxy("edu.kit.tm.telematics.kira")]
    trait KiraProxy {
        async fn get_node_id(&mut self) -> zlink::Result<Result<NodeIdReply, KiraError>>;
        async fn closest(
            &mut self,
            key: &str,
            n: i64,
        ) -> zlink::Result<Result<ClosestReply, KiraError>>;
        async fn next_hop(&mut self, key: &str) -> zlink::Result<Result<NextHopReply, KiraError>>;
        async fn get_contact(
            &mut self,
            node_id: &str,
        ) -> zlink::Result<Result<GetContactReply, KiraError>>;
        #[zlink(more)]
        async fn monitor_contacts(
            &mut self,
            initial: bool,
        ) -> zlink::Result<impl Stream<Item = zlink::Result<Result<MonitorContactsReply, KiraError>>>>;
        /// `MonitorContacts` without the `more` flag.
        #[zlink(rename = "MonitorContacts")]
        async fn monitor_contacts_once(
            &mut self,
            initial: bool,
        ) -> zlink::Result<Result<MonitorContactsReply, KiraError>>;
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
                    NorthboundRequest::NextHop { responder, .. } => {
                        responder.send(NextHop::Local).unwrap();
                    }
                    NorthboundRequest::Contact { id, responder } => {
                        responder.send(Some(contact(id.to_be_bytes()[13]))).unwrap();
                    }
                    NorthboundRequest::MonitorContacts {
                        initial,
                        subscriber,
                    } => {
                        assert!(initial);
                        for event in &monitor_events {
                            subscriber.send(event.clone()).unwrap();
                        }
                        subscribers.push(subscriber);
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
        let stream = Address::try_from(address).unwrap().connect().unwrap();
        zlink::Connection::new(stream.try_into().unwrap())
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

    #[test]
    fn parse_addresses() {
        assert_eq!(
            Address::try_from("unix:/run/kira").unwrap(),
            Address::Path("/run/kira")
        );
        assert_eq!(
            Address::try_from("unix:@kira;mode=0666").unwrap(),
            Address::Abstract("kira")
        );
        for invalid in ["unix:", "unix:@", "tcp:[::1]:9999", "/run/kira"] {
            assert!(Address::try_from(invalid).is_err(), "{invalid}");
        }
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
            raw.contains("# [Supports 'more' flag]\nmethod MonitorContacts("),
            "{raw}"
        );

        // Everything but the comment of the interface itself, which zlink doesn't generate.
        let generated = description.parse().unwrap();
        let file = include_str!("varlink/edu.kit.tm.telematics.kira.varlink");
        let expected = zlink::idl::Interface::try_from(file).unwrap();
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
            conn.monitor_contacts_once(true).await.unwrap(),
            Err(KiraError::ExpectedMore)
        );

        let events: Vec<_> = conn
            .monitor_contacts(true)
            .await
            .unwrap()
            .take(2)
            .map(|reply| reply.unwrap().unwrap().event.kind)
            .collect()
            .await;
        assert_eq!(events, [ContactEventKind::Valid, ContactEventKind::Removed]);
    }

    /// Open `MonitorContacts` streams don't block other clients.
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
                let mut stream = std::pin::pin!(conn.monitor_contacts(true).await.unwrap());
                stream.try_next().await.unwrap().unwrap().unwrap()
            };
            assert_eq!(first.event.kind, ContactEventKind::Valid);
            // keep the connection (and thereby the subscription) open
            monitors.push(conn);
        }

        let mut conn = connect(&address);
        let node = tokio::time::timeout(Duration::from_secs(5), conn.get_node_id())
            .await
            .expect("GetNodeId blocked by open MonitorContacts streams")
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
