//! Implementations of the [AsyncProtocolMessageSender] trait using [tokio] async sockets.
//!
//! The main struct for receiving [ProtocolMessages](ProtocolMessage) is the [UdpSender].

use std::{
    io,
    net::{
        SocketAddr,
        SocketAddrV6,
    },
    sync::Arc,
};

use derive_more::{
    Display,
    Error,
};
use kira_r2kad::domain::{
    InterfaceId,
    IpPrefixes,
    NodeId,
    ProtocolMessageKind,
    UnderlayNeighborId,
};
use tokio::net::UdpSocket;
use tracing::Level;

use super::*;
use crate::{
    format::ProtocolMessageFormat,
    io::{
        ALL_KIRA_NODES,
        stats::MessageStats,
    },
    underlay::{
        UnderlayObserverHandle,
        handle::UnderlayObserverSenderClosedError,
    },
};

/// Defaults to sending the request to multicast if neighbor is not present (which should not
/// happen for physical neighbors).
///
/// Delegates the sending of messages to lower layers based on
/// [UnderlayNeighborInformation](kira_forwarding::underlay::UnderlayNeighborInformation)
#[derive(Debug, Clone)]
pub struct UdpSender {
    socket: Arc<UdpSocket>,
    format: ProtocolMessageFormat,
    underlay_handle: UnderlayObserverHandle,
    port: u16,
    stats: Arc<MessageStats>,
    ip_prefixes: IpPrefixes,
}

impl UdpSender {
    pub(crate) fn from_socket(
        socket: Arc<UdpSocket>,
        port: u16,
        format: ProtocolMessageFormat,
        underlay_handle: UnderlayObserverHandle,
        stats: Arc<MessageStats>,
        ip_prefixes: IpPrefixes,
    ) -> Self {
        Self {
            socket,
            format,
            port,
            underlay_handle,
            stats,
            ip_prefixes,
        }
    }

    fn serialize(&self, message: &ProtocolMessage) -> Result<Vec<u8>, SenderError> {
        let mut buffer = Vec::new();
        // encoding reports ages, which needs the current time; the guard must not be held
        // across an await, as the task may continue on another thread
        let _clock = kira_r2kad::domain::Timestamp::set_clock(std::time::Instant::now());
        self.format
            .serialize(&mut buffer, message)
            .map_err(SenderError::MessageFormat)?;
        Ok(buffer)
    }

    /// Returns the [MessageStats] counting the traffic of this sender and of the
    /// receiver sharing its socket.
    pub fn stats(&self) -> Arc<MessageStats> {
        Arc::clone(&self.stats)
    }

    /// Returns the [SocketAddr] the sender is using.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Joins the [ALL_KIRA_NODES] multicast group on the interface, when it came up.
    ///
    /// The membership lasts while the interface exists, also while it is down, so joining
    /// again after it came up again succeeds as well.
    pub fn join_all_kira_nodes(&self, interface_id: InterfaceId) -> io::Result<()> {
        match self
            .socket
            .join_multicast_v6(&ALL_KIRA_NODES, interface_id.into())
        {
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => Ok(()),
            result => result,
        }
    }

    async fn broadcast_message(
        &mut self,
        kind: ProtocolMessageKind,
        buffer: &[u8],
    ) -> Result<(), SenderError> {
        let indices = self.underlay_handle.get_available().await.map_err(|err| {
            tracing::error!(target: "message_sender", %err, "UnderlayObserverHandle closed");
            SenderError::Closed
        })?;
        tracing::trace!(target: "message_sender", "Broadcasting to {indices:?}");
        for interface_id in indices {
            let dest = SocketAddr::V6(SocketAddrV6::new(
                ALL_KIRA_NODES,
                self.port,
                0,
                interface_id.into(),
            ));

            // FIXME: investigate if we can mitigate sending to unready interfaces
            // currently only experienced in Containernet on startup
            // probably caused by interface going down in between refreshing and sending
            if let Err(err) = self
                .socket
                .send_to(buffer, dest)
                .await
                .map_err(SenderError::SendError)
            {
                self.stats.record_tx_error();
                kira_r2kad::rate_limited!(|suppressed| tracing::error!(
                    target: "message_sender",
                    interface = %interface_id,
                    addr = %ALL_KIRA_NODES,
                    %err,
                    suppressed,
                    "Multicast to interface failed unexpectedly"
                ));
            } else {
                self.stats.record_tx(kind, buffer.len());
            }
        }
        Ok(())
    }

    #[tracing::instrument(
        level = Level::TRACE,
        target = "message_sender",
        skip(self),
        ret(level = Level::TRACE),
    )]
    async fn get_receiver_addr(
        &mut self,
        destination: UnderlayNeighborDestination,
    ) -> Result<Option<SocketAddr>, SenderError> {
        Ok(match destination {
            UnderlayNeighborDestination::Broadcast => None,
            UnderlayNeighborDestination::Multicast(interface_id) => {
                Some(SocketAddrV6::new(ALL_KIRA_NODES, self.port, 0, interface_id.into()).into())
            }
            UnderlayNeighborDestination::UnderlayNeighbor(ulnid) => {
                let neighbor = match self.underlay_handle.get_information(&ulnid).await {
                    Ok(Some(neighbor)) => neighbor,
                    Ok(None) => {
                        return Err(SenderError::Other(Box::new(UnknownUnderlayNeighborErr(
                            ulnid,
                        ))));
                    }
                    Err(UnderlayObserverSenderClosedError) => return Err(SenderError::Closed),
                };

                Some(
                    SocketAddrV6::new(neighbor.ll_ipv6, self.port, 0, neighbor.interface_id.into())
                        .into(),
                )
            }
        })
    }
}

#[derive(Debug, Display, Error)]
#[display("Unable to determine SocketAddr of unknown underlay neighbor {_0}")]
struct UnknownUnderlayNeighborErr(#[error(ignore)] UnderlayNeighborId);

impl AsyncProtocolMessageSender for UdpSender {
    #[tracing::instrument(
        level = Level::TRACE,
        target = "message_sender",
        skip(self),
        fields(
            port = ?self.port,
            format = ?self.format)
    )]
    async fn send_message<M>(
        &mut self,
        message: M,
        destination: UnderlayNeighborDestination,
    ) -> Result<(), SenderError>
    where
        M: Into<ProtocolMessage> + Send + Sync + std::fmt::Debug,
    {
        let message = message.into();
        let kind = message.kind();
        let buffer = self.serialize(&message)?;

        if let Some(receiver_addr) = self.get_receiver_addr(destination).await? {
            tracing::trace!( target: "message_sender", %receiver_addr, "Sending ProtocolMessage");

            if let Err(err) = self.socket.send_to(&buffer, receiver_addr).await {
                self.stats.record_tx_error();
                return Err(err.into());
            }
            self.stats.record_tx(kind, buffer.len());
        } else {
            tracing::trace!( target: "message_sender", "Broadcasting ProtocolMessage");
            self.broadcast_message(kind, &buffer).await?;
        }

        Ok(())
    }

    #[tracing::instrument(
        level = Level::TRACE,
        target = "message_sender",
        skip(self),
        fields(port = ?self.port, format = ?self.format)
    )]
    async fn send_to_node_ip<M>(&mut self, message: M, node: NodeId) -> Result<(), SenderError>
    where
        M: Into<ProtocolMessage> + Send + Sync + std::fmt::Debug,
    {
        let message = message.into();
        let kind = message.kind();
        let buffer = self.serialize(&message)?;
        let receiver_addr = SocketAddr::V6(SocketAddrV6::new(
            self.ip_prefixes.node_ip(&node),
            self.port,
            0,
            0,
        ));
        tracing::trace!(target: "message_sender", %receiver_addr, "Sending ProtocolMessage to NodeIP");

        if let Err(err) = self.socket.send_to(&buffer, receiver_addr).await {
            self.stats.record_tx_error();
            return Err(err.into());
        }
        self.stats.record_tx(kind, buffer.len());
        Ok(())
    }
}
