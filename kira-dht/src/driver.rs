//! Drives the [DHT core](kira_dht_core::Dht) on tokio.
//!
//! The driver does the IO of the core: It receives the application operations from the
//! front ends as [Call]s, the datagrams of other DHT modules from the [UdpLink] and the
//! notifications of kirad, and hands them to the core with the current time. It sends the
//! core's datagrams, answers the calls, and calls the core again when its next timeout
//! is due.
//!
//! [run] is the only loop of the daemon: it waits for whichever comes first, a call, a
//! datagram, a notification of kirad or the core's next timeout, and drains the core's
//! outputs after each. It numbers the calls and keeps their responders by
//! [RequestId] until the core answers; a caller that
//! stopped waiting only has its answer discarded. The loop ends when every
//! [CallSender] is dropped.
//!
//! The current time is tokio's, so a paused tokio clock drives the core as well.
//! [UdpLink] sends through the non-blocking std socket: tokio's `try_send_to` drops the
//! first datagrams until its reactor has seen the socket writable.

use std::{
    collections::HashMap,
    io,
    net::{
        Ipv6Addr,
        SocketAddrV6,
    },
    time::Instant,
};

use kira_dht_core::{
    Dht,
    MAX_DATAGRAM,
    api::{
        Request,
        RequestId,
        Response,
    },
    dht::{
        Input,
        KiraEvent,
        Output,
    },
};
use tokio::{
    net::UdpSocket,
    sync::{
        mpsc,
        oneshot,
    },
};

/// An application operation of a front end, answered via `responder`.
#[derive(Debug)]
pub struct Call {
    /// The operation.
    pub request: Request,
    /// Receives the answer; dropping it means the caller doesn't wait for it anymore.
    pub responder: oneshot::Sender<Response>,
}

/// Buffer size of the call channel.
const CALL_BUFFER: usize = 64;

/// Sender of [Call]s to the driver.
pub type CallSender = mpsc::Sender<Call>;
/// Receiver of [Call]s used by the driver.
pub type CallReceiver = mpsc::Receiver<Call>;

/// Creates the channel connecting front ends with the driver.
pub fn channel() -> (CallSender, CallReceiver) {
    mpsc::channel(CALL_BUFFER)
}

/// UDP port the DHT modules talk to each other on; the same on all nodes.
///
/// kirad uses 19219 for the KIRA protocol.
pub const DEFAULT_PORT: u16 = 19220;

/// UDP socket for the datagrams between DHT modules.
///
/// All DHT modules use the same port.
#[derive(Debug)]
pub struct UdpLink {
    socket: UdpSocket,
    // tokio's `try_send_to` fails until the reactor saw the socket writable, which drops
    // the first datagrams; the non-blocking std socket only fails on a full send buffer
    sender: std::net::UdpSocket,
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
            socket: UdpSocket::from_std(socket)?,
            sender,
            port,
        })
    }

    /// The local port, e.g. if bound to port 0.
    pub fn local_port(&self) -> io::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }

    /// Sends `datagram` to the DHT module of the node with the address `to`.
    pub fn send(&self, to: Ipv6Addr, datagram: &[u8]) {
        let to = SocketAddrV6::new(to, self.port, 0, 0);
        // A full send buffer drops the datagram like the network would.
        // Okay, because UDP is best-effort
        if let Err(e) = self.sender.send_to(datagram, to) {
            tracing::debug!(%to, error = %e, "Sending datagram failed");
        }
    }

    /// Receives the next datagram.
    ///
    /// Cancel safe.
    pub async fn receive(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let (len, _) = self.socket.recv_from(buffer).await?;
        Ok(len)
    }
}

/// Drives `dht` until all senders of `calls` are dropped.
///
/// - `link`: the datagrams from and to other DHT modules.
/// - `calls`: the application operations of the front ends.
/// - `kira`: what kirad tells about this node and its contacts.
pub async fn run(
    mut dht: Dht,
    link: UdpLink,
    mut calls: CallReceiver,
    mut kira: mpsc::UnboundedReceiver<KiraEvent>,
) {
    let mut responders: HashMap<RequestId, oneshot::Sender<Response>> = HashMap::new();
    let mut next_id = 0;
    let mut buffer = vec![0; MAX_DATAGRAM];
    // a closed channel is ready at once, so polling it again would spin
    let mut kirad_events = true;

    loop {
        while let Some(output) = dht.poll_output() {
            match output {
                Output::Datagram { to, datagram } => link.send(to, &datagram),
                Output::Response { id, response } => {
                    // the caller may not wait for the answer anymore
                    if let Some(responder) = responders.remove(&id) {
                        let _ = responder.send(response);
                    }
                }
            }
        }

        let timeout = dht.poll_timeout();
        tokio::select! {
            call = calls.recv() => {
                let Some(Call { request, responder }) = call else {
                    break
                };
                let id = RequestId(next_id);
                next_id += 1;
                responders.insert(id, responder);
                dht.handle_input(Input::Request(id, request), now());
            }
            received = link.receive(&mut buffer) => match received {
                Ok(recv_len) => dht.handle_input(Input::Datagram(buffer[..recv_len].to_vec()), now()),
                Err(e) => tracing::warn!(error = %e, "Receiving datagram failed"),
            },
            event = kira.recv(), if kirad_events => {
                let Some(event) = event else {
                    tracing::warn!("Indefinite isolation: kirad events ended");
                    kirad_events = false;
                    continue
                };
                dht.handle_input(Input::Kira(event), now())
            }
            () = sleep_until(timeout) => dht.handle_timeout(now()),
        }
    }
}

/// The current time of the tokio runtime, which may be paused in tests.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// Sleeps until `deadline`.
///
/// Forever if [`None`].
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kira_dht_core::{
        Node,
        api::{
            Answer,
            EntryType,
            Get,
            Put,
        },
        dht::Config,
    };
    use kira_r2kad::domain::NodeId;

    use super::*;

    #[tokio::test]
    async fn sleep_until_past_deadline_completes() {
        let past = now() - Duration::from_secs(5);
        tokio::time::timeout(Duration::from_secs(1), sleep_until(Some(past)))
            .await
            .expect("completes");
    }

    #[tokio::test]
    async fn udp_link_delivers_datagrams() {
        let mut link = UdpLink::bind(0).unwrap();
        // sends to itself
        link.port = link.local_port().unwrap();
        link.send(Ipv6Addr::LOCALHOST, b"hello");

        let mut buffer = [0; 16];
        assert_eq!(link.receive(&mut buffer).await.unwrap(), 5);
        assert_eq!(&buffer[..5], b"hello");
    }

    async fn call(calls: &CallSender, request: Request) -> Response {
        let (responder, response) = oneshot::channel();
        calls.send(Call { request, responder }).await.unwrap();
        response.await.unwrap()
    }

    /// A node without contacts stores its entries itself.
    #[tokio::test]
    async fn drives_the_core() {
        let link = UdpLink::bind(0).unwrap();
        let dht = Dht::new(Config::default(), crate::secret::random(), 1, now());
        let (calls, receiver) = channel();
        let (kira, events) = mpsc::unbounded_channel();
        let driver = tokio::spawn(run(dht, link, receiver, events));
        kira.send(KiraEvent::Connected(Node {
            id: NodeId::from(1),
            address: Ipv6Addr::LOCALHOST,
            key_ip_prefix: None,
            bucket_size: 20,
        }))
        .unwrap();

        let key = NodeId::from(7);
        let put = Put {
            key,
            entry_type: EntryType::Single,
            selector: None,
            value: b"v".to_vec(),
            lifetime: Some(Duration::from_secs(60)),
            keep_alive: false,
        };
        assert_eq!(
            call(&calls, Request::Put(put)).await,
            Ok(Answer::Put(Duration::from_secs(60)))
        );
        let get = Get {
            key,
            entry_type: None,
            selector: None,
        };
        let Ok(Answer::Get(entry)) = call(&calls, Request::Get(get)).await else {
            panic!("expected the entry");
        };
        assert_eq!(entry.elements[0].value, b"v");

        // stops once the front ends are gone
        drop(calls);
        driver.await.unwrap();
    }
}
