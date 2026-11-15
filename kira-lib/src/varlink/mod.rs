//! [Varlink](https://varlink.org) service exposing the
//! [northbound interface](kira_r2kad::use_cases::northbound) of R²/KAD to overlay
//! applications such as the DHT module.
//!
//! The service implements the interface [`edu.kit.tm.telematics.kira`](INTERFACE)
//! (see `edu.kit.tm.telematics.kira.varlink` for its definition).
//!
//! # Threading
//!
//! The service uses the blocking server of the [varlink] crate which runs on dedicated
//! worker threads (not on the [tokio] runtime). This is required to stream contact
//! notifications (`MonitorContacts` with `more`), which the asynchronous server of the
//! crate doesn't support.
//! Requests are forwarded to the R²/KAD instance via a [NorthboundSender].
//!
//! # Example
//!
//! ```sh
//! varlinkctl call unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.Closest '{"key": "0123456789abcdef0123456789ab", "n": 3}'
//! varlinkctl call --more unix:/run/edu.kit.tm.telematics.kira \
//!     edu.kit.tm.telematics.kira.MonitorContacts '{"initial": true}'
//! ```

#![allow(missing_docs)] // edu_kit_tm_telematics_kira

varlink_derive::varlink_file!(
    edu_kit_tm_telematics_kira,
    "src/varlink/edu.kit.tm.telematics.kira.varlink"
);

use std::{
    str::FromStr,
    thread::JoinHandle,
};

use edu_kit_tm_telematics_kira as iface;
pub use edu_kit_tm_telematics_kira::{
    Contact,
    ContactEvent,
    ContactEventKind,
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
use tokio::sync::mpsc;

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
    /// Varlink address, e.g. `unix:/run/edu.kit.tm.telematics.kira.r2kad` or `tcp:[::1]:9999`.
    pub address: String,
    /// Maximum number of worker threads.
    ///
    /// Each connection occupies a worker; a `MonitorContacts` call occupies it for its lifetime.
    pub max_worker_threads: usize,
    /// IPv6 prefixes used for NodeIDs and PathIDs of KRIA.
    pub ip_prefixes: IpPrefixes,
}

impl Default for VarlinkConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS.to_string(),
            max_worker_threads: 32,
            ip_prefixes: Default::default(),
        }
    }
}

/// Fails if a varlink service is already listening on `address`.
///
/// The listener of the [varlink] crate silently replaces an existing socket file, so
/// a second kirad on the same host would otherwise steal the socket of a running one.
/// Stale socket files (nobody answering) are fine; they are replaced on startup.
///
/// Note: two services starting at the same time may both pass the check.
pub fn ensure_address_unused(address: &str) -> std::io::Result<()> {
    if varlink::Connection::with_address(address).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("a varlink service is already running on {address}"),
        ));
    }
    Ok(())
}

/// Spawns the varlink service on a dedicated thread.
///
/// The thread runs until the listener fails.
///
/// Returns an [AddrInUse](std::io::ErrorKind::AddrInUse) error if a varlink service
/// already answers on the configured address (see [ensure_address_unused]).
pub fn spawn(config: VarlinkConfig, requests: NorthboundSender) -> std::io::Result<JoinHandle<()>> {
    ensure_address_unused(&config.address)?;
    std::thread::Builder::new()
        .name("KIRA varlink".to_string())
        .spawn(move || {
            log::info!(target: "varlink", "Starting varlink service {INTERFACE} on {}", config.address);
            let service = varlink::VarlinkService::new(
                "Karlsruhe Institute of Technology (KIT)",
                "kirad",
                env!("CARGO_PKG_VERSION"),
                env!("CARGO_PKG_HOMEPAGE"),
                vec![Box::new(iface::new(Box::new(KIRAVarlink::new(requests, config.ip_prefixes))))],
            );
            let listen_config = varlink::ListenConfig {
                max_worker_threads: config.max_worker_threads,
                ..Default::default()
            };
            if let Err(e) = varlink::listen(service, &config.address, &listen_config) {
                log::error!(target: "varlink", "Varlink service on {} failed: {e}", config.address);
            }
        })
}

/// Parses a [NodeId] given as hexadecimal string.
fn parse_node_id(value: &str) -> Option<NodeId> {
    NodeId::from_str(value).ok()
}

/// Implementation of the varlink interface forwarding requests to R²/KAD.
struct KIRAVarlink {
    requests: NorthboundSender,
    ip_prefixes: IpPrefixes,
}

/// R²/KAD didn't answer, e.g. because it stopped.
struct Unavailable;

impl KIRAVarlink {
    fn new(requests: NorthboundSender, ip_prefixes: IpPrefixes) -> Self {
        Self {
            requests,
            ip_prefixes,
        }
    }

    /// Sends a request to R²/KAD and blocks until it is answered.
    fn query<T>(
        &self,
        request: impl FnOnce(Responder<T>) -> NorthboundRequest,
    ) -> Result<T, Unavailable> {
        let (responder, mut response) = mpsc::unbounded_channel();
        self.requests
            .blocking_send(request(responder))
            .map_err(|_| Unavailable)?;
        // the responder is dropped if R²/KAD drops the request
        response.blocking_recv().ok_or(Unavailable)
    }

    fn wire_contact(&self, contact: OverlayContact) -> Contact {
        Contact {
            node_id: contact.id.to_string(),
            address: self.ip_prefixes.node_ip(&contact.id).to_string(),
            valid: contact.valid,
            path: contact.path.iter().map(NodeId::to_string).collect(),
        }
    }

    fn wire_contact_event(&self, event: OverlayContactEvent) -> ContactEvent {
        let (kind, contact, replaced) = match event {
            OverlayContactEvent::Valid(contact) => (ContactEventKind::valid, contact, None),
            OverlayContactEvent::Invalid(contact) => (ContactEventKind::invalid, contact, None),
            OverlayContactEvent::Removed(contact) => (ContactEventKind::removed, contact, None),
            OverlayContactEvent::Replaced { old, new } => (
                ContactEventKind::replaced,
                new,
                Some(self.wire_contact(old)),
            ),
        };
        ContactEvent {
            kind,
            contact: self.wire_contact(contact),
            replaced,
        }
    }
}

impl iface::VarlinkInterface for KIRAVarlink {
    fn get_node_id(&self, call: &mut dyn iface::Call_GetNodeId) -> varlink::Result<()> {
        match self.query(NorthboundRequest::NodeId) {
            Ok(node_id) => call.reply(
                node_id.to_string(),
                self.ip_prefixes.node_ip(&node_id).to_string(),
            ),
            Err(Unavailable) => call.reply_unavailable(),
        }
    }

    fn closest(
        &self,
        call: &mut dyn iface::Call_Closest,
        key: String,
        n: i64,
    ) -> varlink::Result<()> {
        let Some(key) = parse_node_id(&key) else {
            return call.reply_invalid_node_id(key);
        };
        let Ok(n) = usize::try_from(n) else {
            return call.reply_invalid_argument("n".to_string());
        };
        match self.query(|responder| NorthboundRequest::Closest { key, n, responder }) {
            Ok(contacts) => {
                call.reply(contacts.into_iter().map(|c| self.wire_contact(c)).collect())
            }
            Err(Unavailable) => call.reply_unavailable(),
        }
    }

    fn next_hop(&self, call: &mut dyn iface::Call_NextHop, key: String) -> varlink::Result<()> {
        let Some(key) = parse_node_id(&key) else {
            return call.reply_invalid_node_id(key);
        };
        match self.query(|responder| NorthboundRequest::NextHop { key, responder }) {
            Ok(NextHop::Local) => call.reply(None),
            Ok(NextHop::Contact(contact)) => call.reply(Some(self.wire_contact(contact))),
            Err(Unavailable) => call.reply_unavailable(),
        }
    }

    fn get_contact(
        &self,
        call: &mut dyn iface::Call_GetContact,
        node_id: String,
    ) -> varlink::Result<()> {
        let Some(id) = parse_node_id(&node_id) else {
            return call.reply_invalid_node_id(node_id);
        };
        match self.query(|responder| NorthboundRequest::Contact { id, responder }) {
            Ok(contact) => call.reply(contact.map(|c| self.wire_contact(c))),
            Err(Unavailable) => call.reply_unavailable(),
        }
    }

    fn monitor_contacts(
        &self,
        call: &mut dyn iface::Call_MonitorContacts,
        initial: bool,
    ) -> varlink::Result<()> {
        if !call.wants_more() {
            return call.reply_expected_more();
        }

        let (subscriber, mut events) = mpsc::unbounded_channel();
        if self
            .requests
            .blocking_send(NorthboundRequest::MonitorContacts {
                initial,
                subscriber,
            })
            .is_err()
        {
            return call.reply_unavailable();
        }

        call.set_continues(true);
        // R²/KAD drops the subscriber once it stops.
        while let Some(event) = events.blocking_recv() {
            // A failing reply means the client disconnected: dropping `events`
            // ends the subscription.
            call.reply(self.wire_contact_event(event))?;
        }

        call.set_continues(false);
        call.reply_unavailable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_node_ids() {
        assert_eq!(
            parse_node_id("0000000000000000000000000001"),
            Some(NodeId::with_lsb(1))
        );
        assert_eq!(parse_node_id("ff"), Some(NodeId::with_lsb(0xff)));
        assert_eq!(parse_node_id(""), None);
        assert_eq!(parse_node_id("xyz"), None);
        // longer than a NodeId
        assert_eq!(parse_node_id("10000000000000000000000000000"), None);
    }

    /// Spawns the service with a fake R²/KAD answering requests and calls it
    /// using the generated client.
    #[test]
    fn service_end_to_end() {
        use iface::VarlinkClientInterface as _;

        let contact = |lsb| OverlayContact {
            id: NodeId::with_lsb(lsb),
            valid: true,
            path: vec![NodeId::with_lsb(lsb)],
        };

        let (sender, mut receiver) = channel();
        // fake R²/KAD
        std::thread::spawn(move || {
            while let Some(request) = receiver.blocking_recv() {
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
                        subscriber
                            .send(OverlayContactEvent::Valid(contact(1)))
                            .unwrap();
                        subscriber
                            .send(OverlayContactEvent::Removed(contact(1)))
                            .unwrap();
                        // dropping the subscriber ends the stream
                    }
                }
            }
        });

        let address = format!("unix:@kira-varlink-test-{}", std::process::id());
        spawn(
            VarlinkConfig {
                address: address.clone(),
                max_worker_threads: 4,
                ..Default::default()
            },
            sender,
        )
        .unwrap();

        // wait for the listener
        let connection = (0..50)
            .find_map(|_| {
                varlink::Connection::with_address(&address)
                    .inspect_err(|_| std::thread::sleep(std::time::Duration::from_millis(20)))
                    .ok()
            })
            .expect("connecting to varlink service failed");
        let mut client = iface::VarlinkClient::new(connection);

        let node = client.get_node_id().call().unwrap();
        assert_eq!(node.node_id, NodeId::with_lsb(0x10).to_string());
        assert_eq!(node.address, "fc00::10");

        let closest = client.closest("7".to_string(), 1).call().unwrap().contacts;
        assert_eq!(closest.len(), 1);
        assert_eq!(closest[0].node_id, NodeId::with_lsb(1).to_string());

        assert!(client.closest("7".to_string(), -1).call().is_err());
        assert!(client.closest("no-hex".to_string(), 1).call().is_err());

        assert_eq!(
            client.next_hop("7".to_string()).call().unwrap().next_hop,
            None
        );
        assert_eq!(
            client
                .get_contact("2".to_string())
                .call()
                .unwrap()
                .contact
                .map(|c| c.node_id),
            Some(NodeId::with_lsb(2).to_string())
        );

        // without `more`
        assert!(client.monitor_contacts(true).call().is_err());

        let events: Vec<_> = client
            .monitor_contacts(true)
            .more()
            .unwrap()
            .take(2)
            .map(|reply| reply.unwrap().event)
            .collect();
        assert_eq!(events[0].kind, ContactEventKind::valid);
        assert_eq!(events[1].kind, ContactEventKind::removed);
    }
}
