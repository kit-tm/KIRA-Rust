//! Interaction with the underlay of the node instance.

pub mod connection;
pub mod handle;
pub mod information_base;

use std::{
    collections::HashSet,
    time::Duration,
};

pub use connection::UnderlayObserverConnection;
pub use handle::UnderlayObserverHandle;
use netlink_packet_route::RouteNetlinkMessage;
use netlink_proto::{
    ConnectionHandle,
    new_connection,
    sys::protocols::NETLINK_ROUTE,
};
use tokio::sync::mpsc::{
    UnboundedReceiver,
    UnboundedSender,
    unbounded_channel,
};

use crate::domain::underlay::{
    InterfaceId,
    UnderlayNeighborUpdate,
};

/// Sender of [UnderlayNeighborUpdates](UnderlayNeighborUpdate).
pub type UnderlayNeighborUpdatesTx = UnboundedSender<UnderlayNeighborUpdate>;

/// Receiver of [UnderlayNeighborUpdates](UnderlayNeighborUpdate).
///
/// The receiver is returned on [observe_underlay].
pub type UnderlayNeighborUpdatesRx = UnboundedReceiver<UnderlayNeighborUpdate>;

/// Create a new [UnderlayObserverConnection] and returns a [handle][UnderlayObserverHandle]
/// to that connection as well as a stream of [UnderlayNeighborUpdates][UnderlayNeighborUpdate].
///
/// A registered neighbor is unregistered with an
/// [UnderlayNeighborDown](UnderlayNeighborUpdate::UnderlayNeighborDown) once it wasn't
/// registered again for `neighbor_timeout`: Every received message registers its sender, so
/// it must exceed the longest interval in which a live neighbor sends a message.
///
/// If the netlink connection utilized by the [UnderlayObserverConnection] can't be established
/// successfully an io error is returned.
///
/// # Example
///
/// This example shows how to listen to all [UnderlayNeighborUpdates][UnderlayNeighborUpdate]
/// and register new [UnderlayNeighbors](crate::domain::underlay::UnderlayNeighbor) simultaneously.
///
/// ```
/// use std::net::Ipv6Addr;
/// use std::num::NonZeroUsize;
///
/// use tokio::time::{sleep, Duration, timeout};
///
/// use kira_lib::domain::underlay::{InterfaceId, UnderlayNeighbor, UnderlayNeighborId};
/// use kira_lib::underlay::observe_underlay;
///
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (conn, mut handle, mut updates, _) =
///         observe_underlay(Default::default(), Duration::from_secs(120)).unwrap();
///
///     // start listening on interface changes
///     // automatically populates UnderlayInformationBase with currently present interfaces
///     tokio::spawn(conn);
///
///     tokio::spawn(async move {
///         // wait for the connection to populate UnderlayInformationBase with
///         // existing interfaces.
///         sleep(Duration::from_secs(5)).await;
///
///         // register underlay neighbor
///         let loopback = InterfaceId::try_from(1).unwrap();
///         let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 42);
///         let neighbor = UnderlayNeighbor::new(ip, loopback);
///
///         let ulnid = handle.register_neighbor(neighbor)
///             .await
///             .expect("loopback should have been upped");
///
///         // and get information back
///         let information = handle.get_information(&ulnid).await.unwrap();
///         println!("Information on {ulnid:?}: {information:?}");
///     });
///
///     // print updates for 10 seconds
///     let output_loop = async move {
///         while let Some(update) = updates.recv().await {
///             println!("Update: {update:?}");
///         }
///     };
///     timeout(Duration::from_secs(10), output_loop).await;
/// }
/// ```
pub fn observe_underlay(
    excluded_interfaces: HashSet<InterfaceId>,
    neighbor_timeout: Duration,
) -> std::io::Result<(
    UnderlayObserverConnection,
    UnderlayObserverHandle,
    UnderlayNeighborUpdatesRx,
    ConnectionHandle<RouteNetlinkMessage>,
)> {
    let (connection, raw_handle, messages) = new_connection(NETLINK_ROUTE)?;
    let (updates_tx, updates_rx) = unbounded_channel();
    let (handle_tx, handle_rx) = unbounded_channel();

    let connection = UnderlayObserverConnection::new(
        excluded_interfaces,
        neighbor_timeout,
        connection,
        raw_handle.clone(),
        messages,
        updates_tx,
        handle_rx,
    )?;
    let handle = UnderlayObserverHandle::new(handle_tx);

    Ok((connection, handle, updates_rx, raw_handle))
}

/// Forwards every update of `updates` to each of `receivers`, after `inspect` saw it.
///
/// Ends as soon as `updates` or one of the `receivers` is closed.
///
/// Not a [broadcast](tokio::sync::broadcast) channel: it drops the updates of a receiver that
/// falls behind, which would silently leave the receiver's view of the underlay neighbors wrong.
pub async fn fan_out(
    mut updates: UnderlayNeighborUpdatesRx,
    receivers: Vec<UnderlayNeighborUpdatesTx>,
    mut inspect: impl FnMut(&UnderlayNeighborUpdate),
) {
    while let Some(update) = updates.recv().await {
        inspect(&update);
        if receivers
            .iter()
            .any(|receiver| receiver.send(update.clone()).is_err())
        {
            break;
        }
    }
    log::debug!(target: "underlay_observer", "fan out of underlay updates finished");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fan_out_delivers_every_update_to_every_receiver() {
        let interface = InterfaceId::try_from(1).unwrap();
        let (updates_tx, updates) = unbounded_channel();
        let (a_tx, mut a) = unbounded_channel();
        let (b_tx, mut b) = unbounded_channel();
        for _ in 0..3 {
            updates_tx
                .send(UnderlayNeighborUpdate::InterfaceUp(interface))
                .unwrap();
        }
        drop(updates_tx);

        let mut inspected = 0;
        fan_out(updates, vec![a_tx, b_tx], |_| inspected += 1).await;

        assert_eq!(inspected, 3);
        for receiver in [&mut a, &mut b] {
            let mut received = 0;
            while receiver.try_recv().is_ok() {
                received += 1;
            }
            assert_eq!(received, 3);
        }
    }

    #[tokio::test]
    async fn fan_out_ends_with_a_closed_receiver() {
        let interface = InterfaceId::try_from(1).unwrap();
        let (updates_tx, updates) = unbounded_channel();
        let (a_tx, a) = unbounded_channel();
        drop(a);
        updates_tx
            .send(UnderlayNeighborUpdate::InterfaceUp(interface))
            .unwrap();

        // returns although `updates` is still open
        fan_out(updates, vec![a_tx], |_| {}).await;
    }
}
