//! Sending RPCs and matching their responses.
//!
//! Datagrams go to the IPv6 address of a node via a [Link]. In production this is
//! an UDP socket on the DHT port ([UdpLink]). Incoming datagrams are handed to
//! [Transport::receive], which completes the matching pending request or
//! returns the message as a request.

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt,
    io,
    net::{
        Ipv6Addr,
        SocketAddrV6,
    },
    rc::Rc,
    time::Duration,
};

use derive_more::Display;
use tokio::{
    net::UdpSocket,
    sync::oneshot,
};

use crate::rpc::{
    Body,
    MAX_DATAGRAM,
    Message,
};

/// Sends datagrams to the DHT module of a node.
pub trait Link {
    /// Sends `datagram` to the node with the IPv6 address `to`; best effort.
    fn send(&self, to: Ipv6Addr, datagram: &[u8]);
}

/// [Link] over a UDP socket
///
/// All DHT modules use the same port.
#[derive(Debug, Clone)]
pub struct UdpLink {
    socket: Rc<UdpSocket>,
    // tokio's `try_send_to` fails until the reactor saw the socket writable, which drops
    // the first datagrams; the non-blocking std socket only fails on a full send buffer
    sender: Rc<std::net::UdpSocket>,
    port: u16,
}

impl UdpLink {
    /// Binds a UDP socket on all addresses and `port`.
    ///
    /// Must be called within a tokio runtime.
    pub fn bind(port: u16) -> io::Result<Self> {
        let socket = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port))?;
        socket.set_nonblocking(true)?;
        let sender = socket.try_clone()?;
        Ok(Self {
            socket: Rc::new(UdpSocket::from_std(socket)?),
            sender: Rc::new(sender),
            port,
        })
    }

    /// The local port, e.g. if bound to port 0.
    pub fn local_port(&self) -> io::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }

    /// Receives the next datagram.
    pub async fn receive(&self) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0; MAX_DATAGRAM];
        let (len, _) = self.socket.recv_from(&mut buffer).await?;
        buffer.truncate(len);
        Ok(buffer)
    }
}

impl Link for UdpLink {
    fn send(&self, to: Ipv6Addr, datagram: &[u8]) {
        let to = SocketAddrV6::new(to, self.port, 0, 0);
        // UDP is best effort; a full send buffer drops the datagram like the network would
        if let Err(e) = self.sender.send_to(datagram, to) {
            tracing::debug!(%to, error = %e, "Sending datagram failed");
        }
    }
}

/// Why an RPC got no response.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq)]
pub enum RpcFailure {
    /// No response within the RPC timeout.
    #[display("no response in time")]
    Timeout,
    /// The request can't be encoded, e.g. a value too large for a datagram.
    #[display("message too large")]
    TooLarge,
}

/// Sends requests and responses, and matches responses to pending requests by nonce.
///
/// Single-threaded: shared via `Rc` by the tasks of the DHT core.
pub struct Transport {
    link: Box<dyn Link>,
    timeout: Duration,
    pending: RefCell<HashMap<u64, oneshot::Sender<Body>>>,
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transport")
            .field("timeout", &self.timeout)
            .field("pending", &self.pending.borrow().len())
            .finish_non_exhaustive()
    }
}

impl Transport {
    /// A transport over `link` waiting `timeout` for responses.
    pub fn new(link: impl Link + 'static, timeout: Duration) -> Self {
        Self {
            link: Box::new(link),
            timeout,
            pending: RefCell::new(HashMap::new()),
        }
    }

    /// Sends `message` to `to`; fails if it can't be encoded into a datagram.
    pub fn send(&self, to: Ipv6Addr, message: &Message) -> Result<(), RpcFailure> {
        let datagram = message.encode().map_err(|_| RpcFailure::TooLarge)?;
        if datagram.len() > MAX_DATAGRAM {
            return Err(RpcFailure::TooLarge);
        }
        self.link.send(to, &datagram);
        Ok(())
    }

    /// Sends a request with a new nonce to `to` and waits for its response.
    pub async fn request(&self, to: Ipv6Addr, body: Body) -> Result<Body, RpcFailure> {
        let (nonce, response) = self.register();
        let guard = Unregister {
            transport: self,
            nonce,
        };
        self.send(to, &Message::new(nonce, body))?;
        let result = tokio::time::timeout(self.timeout, response).await;
        drop(guard);
        match result {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(_)) | Err(_) => Err(RpcFailure::Timeout),
        }
    }

    /// Sends a request without waiting for a response, e.g. a full restore.
    pub fn notify(&self, to: Ipv6Addr, body: Body) -> Result<(), RpcFailure> {
        self.send(to, &Message::new(rand::random(), body))
    }

    /// Hands an incoming datagram to the transport.
    ///
    /// Completes the pending request of a response and returns `None`. Returns requests
    /// for the DHT core to handle. Drops malformed datagrams and unexpected responses.
    pub fn receive(&self, datagram: &[u8]) -> Option<Message> {
        let message = match Message::decode(datagram) {
            Ok(message) => message,
            Err(e) => {
                tracing::debug!(error = %e, "Dropping malformed datagram");
                return None;
            }
        };
        if message.body.is_request() {
            return Some(message);
        }
        match self.pending.borrow_mut().remove(&message.nonce) {
            // the requester may have given up meanwhile
            Some(waiting) => drop(waiting.send(message.body)),
            None => tracing::debug!(nonce = message.nonce, "Dropping unexpected response"),
        }
        None
    }

    /// Number of requests waiting for a response.
    pub fn pending(&self) -> usize {
        self.pending.borrow().len()
    }

    fn register(&self) -> (u64, oneshot::Receiver<Body>) {
        let (sender, receiver) = oneshot::channel();
        let mut pending = self.pending.borrow_mut();
        loop {
            let nonce = rand::random();
            if let std::collections::hash_map::Entry::Vacant(entry) = pending.entry(nonce) {
                entry.insert(sender);
                return (nonce, receiver);
            }
        }
    }
}

/// Removes a pending request when its future completes or is dropped.
struct Unregister<'a> {
    transport: &'a Transport,
    nonce: u64,
}

impl Drop for Unregister<'_> {
    fn drop(&mut self) {
        self.transport.pending.borrow_mut().remove(&self.nonce);
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! An in-memory network of [Link]s for tests.

    use std::{
        cell::RefCell,
        collections::{
            HashMap,
            HashSet,
        },
        net::Ipv6Addr,
        rc::Rc,
    };

    use tokio::sync::mpsc;

    use super::Link;

    /// Delivers datagrams between the nodes attached to it, unless they're cut off.
    #[derive(Debug, Default, Clone)]
    pub struct Network {
        inner: Rc<RefCell<Inner>>,
    }

    #[derive(Debug, Default)]
    struct Inner {
        nodes: HashMap<Ipv6Addr, mpsc::UnboundedSender<Vec<u8>>>,
        down: HashSet<Ipv6Addr>,
        sent: HashMap<Ipv6Addr, usize>,
    }

    impl Network {
        /// Attaches the node `address`.
        ///
        /// Returns its link and its incoming datagrams.
        pub fn attach(&self, address: Ipv6Addr) -> (NetworkLink, mpsc::UnboundedReceiver<Vec<u8>>) {
            let (sender, receiver) = mpsc::unbounded_channel();
            self.inner.borrow_mut().nodes.insert(address, sender);
            (
                NetworkLink {
                    network: self.clone(),
                    from: address,
                },
                receiver,
            )
        }

        /// Drops all datagrams from and to `address`, or delivers them again.
        pub fn set_down(&self, address: Ipv6Addr, down: bool) {
            let mut inner = self.inner.borrow_mut();
            if down {
                inner.down.insert(address);
            } else {
                inner.down.remove(&address);
            }
        }

        /// Number of datagrams sent so far, including dropped ones.
        pub fn sent(&self) -> usize {
            self.inner.borrow().sent.values().sum()
        }

        /// Number of datagrams sent by `address` so far, including dropped ones.
        pub fn sent_by(&self, address: Ipv6Addr) -> usize {
            self.inner.borrow().sent.get(&address).copied().unwrap_or(0)
        }
    }

    /// The [Link] of a node attached to a [Network].
    #[derive(Debug, Clone)]
    pub struct NetworkLink {
        network: Network,
        from: Ipv6Addr,
    }

    impl Link for NetworkLink {
        fn send(&self, to: Ipv6Addr, datagram: &[u8]) {
            let mut inner = self.network.inner.borrow_mut();
            *inner.sent.entry(self.from).or_default() += 1;
            if inner.down.contains(&self.from) || inner.down.contains(&to) {
                return;
            }
            if let Some(node) = inner.nodes.get(&to) {
                let _ = node.send(datagram.to_vec());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        testing::Network,
        *,
    };
    use crate::rpc::RpcError;

    const A: Ipv6Addr = Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1);
    const B: Ipv6Addr = Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 2);

    fn request() -> Body {
        Body::Restore(crate::rpc::RestoreReq {
            origin: crate::rpc::Origin {
                id: 1.into(),
                address: A,
            },
            key: 1.into(),
            entry_type: crate::rpc::WireEntryType::Single,
            acknowledge: true,
            units: crate::rpc::List(Vec::new()),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn matches_responses_by_nonce() {
        let network = Network::default();
        let (link_a, mut incoming_a) = network.attach(A);
        let (link_b, mut incoming_b) = network.attach(B);
        let a = Transport::new(link_a, Duration::from_secs(5));
        let b = Transport::new(link_b, Duration::from_secs(5));

        let responder = async {
            let datagram = incoming_b.recv().await.unwrap();
            let request = b.receive(&datagram).expect("a request");
            // an unrelated response is dropped
            b.send(
                A,
                &Message::new(request.nonce ^ 1, Body::Error(RpcError::NotFound)),
            )
            .unwrap();
            b.send(
                A,
                &Message::new(request.nonce, Body::Error(RpcError::Token)),
            )
            .unwrap();
        };
        let receiver = async {
            for _ in 0..2 {
                let datagram = incoming_a.recv().await.unwrap();
                assert!(a.receive(&datagram).is_none());
            }
        };
        let (response, (), ()) = tokio::join!(a.request(B, request()), responder, receiver);
        assert_eq!(response, Ok(Body::Error(RpcError::Token)));
        assert_eq!(a.pending(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_without_response() {
        let network = Network::default();
        let (link, _incoming) = network.attach(A);
        // B is attached but unreachable
        let (_, mut incoming_b) = network.attach(B);
        network.set_down(B, true);
        let transport = Transport::new(link, Duration::from_secs(5));
        let start = tokio::time::Instant::now();
        assert_eq!(
            transport.request(B, request()).await,
            Err(RpcFailure::Timeout)
        );
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert_eq!(transport.pending(), 0);
        assert!(incoming_b.try_recv().is_err());
        assert_eq!(network.sent(), 1);
    }

    #[tokio::test]
    async fn refuses_oversized_messages() {
        let network = Network::default();
        let (link, _incoming) = network.attach(A);
        let transport = Transport::new(link, Duration::from_secs(5));
        let mut body = request();
        if let Body::Restore(restore) = &mut body {
            let unit = crate::rpc::WireUnit {
                key: crate::rpc::WireOption(None),
                revision: 1,
                exists: true,
                remaining: crate::rpc::Millis(1),
                token: crate::token::Token([0; 32]),
                value: crate::rpc::WireOption(Some(crate::rpc::WireUnitValue::Bytes(
                    crate::rpc::Bytes(vec![0; 60_000]),
                ))),
            };
            restore.units.0 = vec![unit.clone(), unit];
        }
        assert_eq!(transport.notify(B, body), Err(RpcFailure::TooLarge));
        assert_eq!(network.sent(), 0);
    }

    #[tokio::test]
    async fn udp_link_delivers_datagrams() {
        let mut link = UdpLink::bind(0).unwrap();
        // sends to itself
        link.port = link.local_port().unwrap();
        link.send(Ipv6Addr::LOCALHOST, b"hello");
        assert_eq!(link.receive().await.unwrap(), b"hello");
    }
}
