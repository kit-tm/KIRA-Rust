//! Type definitions containing everything related to [ProtocolMessage](kira_r2kad::domain::ProtocolMessage) transmission.

use std::{
    io,
    net::{
        Ipv6Addr,
        SocketAddr,
    },
};

use derive_more::{
    Display,
    Error,
};

pub mod receiver;
pub mod sender;
pub mod stats;

/// Well-known link-local multicast address `ALL-KIRA-NODES`.
///
/// This should reach all nodes running a KIRA instance
pub const ALL_KIRA_NODES: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);

#[derive(Debug, Display, Error)]
/// Fatal errors when creating a socket listening for R²/KAD protocol messages.
pub enum SocketCreationErr {
    /// Failed to bind socket to address.
    #[display("Failed to bind socket to address {_1}")]
    BindFailed(io::Error, SocketAddr),
}

/// Utilities for sending and receiving [ProtocolMessages](kira_r2kad::domain::ProtocolMessage)
/// using async [tokio] channels.
#[cfg(feature = "udp-tokio")]
pub mod udp {
    use std::{
        collections::HashSet,
        net::SocketAddr,
        sync::Arc,
    };

    use kira_r2kad::domain::{
        InterfaceId,
        IpPrefixes,
        NodeId,
    };
    use tokio::net::UdpSocket;

    use crate::{
        format::ProtocolMessageFormat,
        io::{
            SocketCreationErr,
            receiver::udp_tokio::UdpReceiver,
            sender::udp_tokio::UdpSender,
            stats::MessageStats,
        },
        underlay::UnderlayObserverHandle,
    };

    /// Creates a asynchronous I/O Channel consisting of one [UdpSender] and
    /// one [UdpReceiver] with UDP implementations.
    ///
    /// The [UdpSender] and [UdpReceiver] share the same
    /// [tokio::net::UdpSocket].
    /// This way multiple senders can send and multiple receivers can receive from the
    /// same [tokio::net::UdpSocket].
    /// But all [ProtocolMessages](kira_r2kad::domain::ProtocolMessage) will only arrive
    /// *at one receiver* at the time.
    ///
    /// Both count their traffic in the same [MessageStats], see [UdpSender::stats].
    ///
    /// The socket joins the [ALL_KIRA_NODES](crate::io::ALL_KIRA_NODES) multicast group
    /// on no interface yet: call [UdpSender::join_all_kira_nodes] for every interface that
    /// comes up. So the node can start before any interface is up.
    pub async fn async_channel(
        port: u16,
        format: ProtocolMessageFormat,
        underlay_handle: UnderlayObserverHandle,
        excluded_interfaces: HashSet<InterfaceId>,
        root_id: NodeId,
        ip_prefixes: IpPrefixes,
    ) -> Result<(UdpSender, UdpReceiver), SocketCreationErr> {
        let socket_addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], port));
        let udp_socket = UdpSocket::bind(socket_addr)
            .await
            .map_err(|e| SocketCreationErr::BindFailed(e, socket_addr))?;
        let socket = Arc::new(udp_socket);
        let stats = Arc::new(MessageStats::new());
        let sender = UdpSender::from_socket(
            socket.clone(),
            port,
            format,
            underlay_handle.clone(),
            stats.clone(),
            ip_prefixes,
        );
        let receiver = UdpReceiver::from_socket(
            socket,
            format,
            underlay_handle,
            excluded_interfaces,
            root_id,
            stats,
            ip_prefixes,
        );
        Ok((sender, receiver))
    }
}
