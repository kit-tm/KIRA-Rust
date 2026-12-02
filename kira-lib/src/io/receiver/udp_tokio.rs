//! Implementations of the [AsyncProtocolMessageReceiver] trait using [tokio] async sockets.
//!
//! The main struct for receiving [ProtocolMessages](ProtocolMessage) is the [UdpReceiver].

use std::{
    collections::HashSet,
    net::SocketAddr,
    num::NonZeroU32,
    sync::Arc,
    time::Instant,
};

use kira_r2kad::domain::{
    IpPrefixes,
    NodeId,
    ProtocolMessageKind,
};
use tokio::net::UdpSocket;

use super::*;
use crate::{
    domain::underlay::UnderlayNeighbor,
    format::ProtocolMessageFormat,
    io::stats::MessageStats,
    underlay::{
        UnderlayObserverHandle,
        handle::UnderlayObserverHandleError,
        information_base::UnderlayNeighborInterfaceDownError,
    },
};

/// Maximum Transmission Unit (MTU). In general the MTU is actually smaller due to
/// network restrictions. But to be safe we use this.
const MTU_BYTES: usize = 65536;

/// An [AsyncProtocolMessageReceiver] implementation using UDP.
///
/// The buffer used for messages is not shared between (cloned) instances of [UdpReceiver].
///
/// The used [UdpSocket] binds to all available IPv6 interfaces and maps the incoming IP
/// addresses to [UnderlayNeighborIds][UnderlayNeighborId] using an [UnderlayObserverHandle].
#[derive(derive_more::Debug)]
pub struct UdpReceiver {
    #[debug(skip)]
    buffer: Box<[u8; MTU_BYTES]>,
    socket: Arc<UdpSocket>,
    format: ProtocolMessageFormat,
    underlay_handle: UnderlayObserverHandle,
    excluded_interfaces: HashSet<InterfaceId>,
    root_id: NodeId,
    stats: Arc<MessageStats>,
    ip_prefixes: IpPrefixes,
}

impl Clone for UdpReceiver {
    /// Clones the [UdpReceiver] with a new buffer.
    fn clone(&self) -> Self {
        Self {
            buffer: Box::new([0u8; MTU_BYTES]),
            socket: Arc::clone(&self.socket),
            format: self.format,
            underlay_handle: self.underlay_handle.clone(),
            excluded_interfaces: self.excluded_interfaces.clone(),
            root_id: self.root_id,
            stats: Arc::clone(&self.stats),
            ip_prefixes: self.ip_prefixes,
        }
    }
}

impl UdpReceiver {
    /// Creates a new [UdpReceiver] from a given socket.
    pub(crate) fn from_socket(
        socket: Arc<UdpSocket>,
        format: ProtocolMessageFormat,
        underlay_handle: UnderlayObserverHandle,
        excluded_interfaces: HashSet<InterfaceId>,
        root_id: NodeId,
        stats: Arc<MessageStats>,
        ip_prefixes: IpPrefixes,
    ) -> Self {
        // processing may lag behind receiving under load
        if let Err(err) = super::timestamp::enable(&socket) {
            tracing::warn!(%err, "Failed to enable kernel timestamps of received messages");
        }
        // Don't receive multicast ULNHello the node sent itself.
        if let Err(err) = socket.set_multicast_loop_v6(false) {
            tracing::warn!(%err, "Failed to disable multicast IPv6 loopback");
            // no error since we still drop them if received
        }

        Self {
            buffer: Box::new([0u8; MTU_BYTES]),
            socket,
            format,
            underlay_handle,
            excluded_interfaces,
            root_id,
            stats,
            ip_prefixes,
        }
    }

    /// Accepts a DHT message another node sent to the NodeIP of this node via the forwarding
    /// tier, returning the sender.
    fn node_ip_message(
        &self,
        source: &std::net::Ipv6Addr,
        message: &ProtocolMessage,
    ) -> Option<NodeId> {
        let sender = self.ip_prefixes.node_id(source)?;
        let dht_message = matches!(
            message.kind(),
            ProtocolMessageKind::StoreReq
                | ProtocolMessageKind::StoreRsp
                | ProtocolMessageKind::FetchReq
                | ProtocolMessageKind::FetchRsp
        );
        (dht_message && sender != self.root_id).then_some(sender)
    }

    fn deserialize(&self, buffer: &[u8], received_at: Instant) -> Option<ProtocolMessage> {
        // decoded information is dated by its reported age relative to the time of receipt
        let _clock = kira_r2kad::domain::Timestamp::set_clock(received_at);
        let deserialized = match self.format.deserialize(buffer) {
            Ok(message) => message,
            Err(e) => {
                tracing::error!(target: "message_receiver", err=%e, "Received invalid serialized message");
                return None;
            }
        };

        Some(deserialized)
    }

    /// Returns the actually bound local address.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

impl AsyncProtocolMessageReceiver for UdpReceiver {
    #[tracing::instrument(
        level = tracing::Level::DEBUG,
        target = "message_receiver",
        fields(
            message = tracing::field::Empty
        )
    )]
    async fn recv(&mut self) -> Option<Result<ReceivedMessage, RecvError>> {
        let socket = Arc::clone(&self.socket);
        loop {
            let (received_bytes, received_from, received_at) =
                match super::timestamp::recv_from(&socket, self.buffer.as_mut_slice()).await {
                    Ok(received) => received,
                    Err(e) => {
                        tracing::error!(
                        target: "message_receiver",
                        io_error=%e,
                        "Failed to receive data from socket");
                        return Some(Err(RecvError::from(e)));
                    }
                };
            let received_from = match received_from {
                SocketAddr::V6(addr) => addr,
                addr => unreachable!("Received Non-IPv6 Packet from {addr}"),
            };

            let Some(interface_id) = NonZeroU32::new(received_from.scope_id()) else {
                // not from a link-local address: only DHT messages to the NodeIP of this node
                if self.ip_prefixes.node_id(received_from.ip()).is_some()
                    && let Some(message) =
                        self.deserialize(&self.buffer[..received_bytes], received_at)
                    && let Some(sender) = self.node_ip_message(received_from.ip(), &message)
                {
                    self.stats.record_rx(message.kind(), received_bytes);
                    return Some(Ok((message, MessageSource::NodeIp(sender), received_at)));
                }
                tracing::trace!(
                    target: "message_receiver",
                    source = %received_from,
                    reason = "Ignoring message from a non-link-local address that isn't a DHT message from a NodeIP",
                    "Dropping message",
                );
                continue;
            };
            let interface_id = interface_id.into();

            // ignore incoming messages from excluded interfaces
            // otherwise it will error determining the ulnid
            if self.excluded_interfaces.contains(&interface_id) {
                tracing::trace!(
                    target: "message_receiver",
                    %interface_id,
                    reason = "Received on ignored interface",
                    "Dropping message"
                );
                continue;
            }

            let Some(message) = self.deserialize(&self.buffer[..received_bytes], received_at)
            else {
                self.stats.record_rx_invalid(received_bytes);
                continue;
            };
            let span = tracing::Span::current();
            if !span.is_disabled() {
                span.record("message", format!("{message:?}"));
            }

            if message.kind() == ProtocolMessageKind::ULNHello && message.source() == &self.root_id
            {
                // IPV6_MULTICAST_LOOP should be set
                std::hint::cold_path();
                tracing::warn!(
                    target: "message_receiver",
                    ?message,
                    reason = "Ignoring ULNHello from us",
                    "Dropping message",
                );
                continue;
            }

            self.stats.record_rx(message.kind(), received_bytes);

            let neighbor = UnderlayNeighbor::new(*received_from.ip(), interface_id);
            let ulnid = match self.underlay_handle.register_neighbor(neighbor).await {
                Ok(ulnid) => ulnid,
                Err(err @ UnderlayObserverHandleError::Closed(_)) => {
                    tracing::error!(target: "message_receiver", %err);
                    // fatal error if we can't query underlay observer anymore
                    return Some(Err(RecvError::Closed));
                }
                Err(UnderlayObserverHandleError::InterfaceDown(
                    UnderlayNeighborInterfaceDownError(id),
                )) => {
                    tracing::warn!(
                        target: "message_receiver",
                        interface_id=%id,
                        "Interface down before able to determine underlay neighbor id of message"
                    );

                    let mut ids = HashSet::with_capacity(1);
                    ids.insert(id);
                    return Some(Err(RecvError::InterfacesDown(ids)));
                }
            };

            return Some(Ok((
                message,
                MessageSource::UnderlayNeighbor(ulnid),
                received_at,
            )));
        }
    }
}
