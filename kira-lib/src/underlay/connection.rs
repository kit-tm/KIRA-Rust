//! Netlink [Connection](RtNetlinkConnection) managing for observing and collecting changes in the underlay.
//!
//! The main struct is the [UnderlayObserverConnection] which drives the progress
//! of the Netlink [Connection](RtNetlinkConnection).

use std::{
    collections::HashSet,
    future::Future,
    num::NonZeroU32,
    pin::Pin,
    task::Poll,
    time::Duration,
};

use futures::{
    FutureExt,
    SinkExt,
    StreamExt,
    channel::mpsc::{
        UnboundedReceiver,
        unbounded,
    },
};
use netlink_packet_core::{
    NLM_F_DUMP,
    NLM_F_REQUEST,
    NetlinkHeader,
    NetlinkMessage,
    NetlinkPayload,
};
use netlink_packet_route::{
    RouteNetlinkMessage,
    link::{
        AfSpecInet6,
        AfSpecUnspec,
        LinkAttribute,
        LinkLayerType,
        LinkMessage,
        State,
    },
};
use netlink_proto::{
    Connection,
    ConnectionHandle,
    sys::{
        AsyncSocket,
        SocketAddr,
    },
};
use tracing::{
    instrument,
    trace_span,
};

use super::{
    handle::UnderlayObserverHandleRequest,
    information_base::UnderlayInformationBase,
    *,
};
use crate::domain::underlay::{
    Interface,
    InterfaceId,
    UnderlayNeighborId,
    UnderlayNeighborUpdate,
};

const RTMGRP_LINK: u32 = 1; // to not depend on rtnetlink just for this constant

type RtNetlinkReceiver = UnboundedReceiver<(NetlinkMessage<RouteNetlinkMessage>, SocketAddr)>;
/// [Connection] to Netlink which receives updates to [Interfaces](Interface) of the underlay.
pub type RtNetlinkConnection = Connection<RouteNetlinkMessage>;

#[derive(derive_more::Debug)]
struct UnderlayObserverInnerConnection {
    #[debug(ignore)]
    connection: RtNetlinkConnection,
}

impl UnderlayObserverInnerConnection {
    pub fn new(mut connection: RtNetlinkConnection) -> std::io::Result<Self> {
        // bind socket to receive link change events
        let socket = connection.socket_mut().socket_mut();
        socket.bind(&SocketAddr::new(0, RTMGRP_LINK))?;

        Ok(Self {
            connection,
            //netlink_handle,
        })
    }
}

impl Future for UnderlayObserverInnerConnection {
    type Output = ();

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        log::trace!(target: "underlay_observer::connection", "Polling UnderlayConnection");
        // simple delegation to connection for now
        Pin::new(&mut self.get_mut().connection).poll(cx)
    }
}

/// Processing struct for handling underlay changes.
///
/// The [UnderlayObserverConnection] should usually be spawned in a thread using [tokio::spawn].
#[derive(Debug)]
pub struct UnderlayObserverConnection {
    information_base: UnderlayInformationBase,
    excluded_interfaces: HashSet<InterfaceId>,

    connection: Option<UnderlayObserverInnerConnection>,

    /// Neighbors not heard from for this long are gone.
    neighbor_timeout: Duration,
    neighbor_expiry: tokio::time::Interval,

    // channels
    rt_messages: Option<UnboundedReceiver<NetlinkMessage<RouteNetlinkMessage>>>,
    updates_tx: Option<UnderlayNeighborUpdatesTx>,
    handle_rx: Option<tokio::sync::mpsc::UnboundedReceiver<UnderlayObserverHandleRequest>>,
}

impl UnderlayObserverConnection {
    pub(super) fn new(
        excluded_interfaces: HashSet<InterfaceId>,
        neighbor_timeout: Duration,
        connection: RtNetlinkConnection,
        rt_handle: ConnectionHandle<RouteNetlinkMessage>,
        mut rt_messages: RtNetlinkReceiver,
        updates_tx: UnderlayNeighborUpdatesTx,
        handle_rx: tokio::sync::mpsc::UnboundedReceiver<UnderlayObserverHandleRequest>,
    ) -> std::io::Result<Self> {
        // TODO: move futures into poll
        let (mut init_tx, mut init_rx) = unbounded();
        // get situation on startup
        tokio::task::Builder::new().name("Netlink initial state query").spawn(async move {
            // Create the netlink message that requests the links to be dumped
            let mut nl_hdr = NetlinkHeader::default();
            nl_hdr.flags = NLM_F_DUMP | NLM_F_REQUEST;

            let msg = NetlinkMessage::new(
                nl_hdr,
                <NetlinkPayload<RouteNetlinkMessage>>::from(RouteNetlinkMessage::GetLink(
                    LinkMessage::default(),
                )),
            );

            // Send the request
            log::debug!(target: "underlay_observer::connection", "Sending initial request: {msg:?}");
            let request = rt_handle.request(msg, SocketAddr::new(0, 0));
            let mut response = request.expect("request should complete successfully");

            // Relay all the messages received in response
            while let Some(message) = response.next().await {
                log::trace!(target: "underlay_observer::connection", "processing initial message: {message:?}");
                if init_tx.send(message).await.is_err() {
                    // the fan in below stopped with the observer connection
                    break;
                }
            }
        }).unwrap();

        // join initial and rt_messages channel
        let (mut messages_tx, messages_rx) = unbounded();
        tokio::task::Builder::new().name("Netlink Message fan in").spawn(async move {
            log::trace!(target: "underlay_observer::connection", "joining rt_messages and initial messages");

            // initial messages
            while let Some(message) = init_rx.next().await {
                if messages_tx.send(message).await.is_err() {
                    log::debug!(target: "underlay_observer::connection", "observer connection stopped");
                    return;
                }
            }

            log::trace!(target: "underlay_observer::connection", "initial messages finished");

            // rt_messages
            while let Some((message, _)) = rt_messages.next().await {
                if messages_tx.send(message).await.is_err() {
                    log::debug!(target: "underlay_observer::connection", "observer connection stopped");
                    return;
                }
            }
        }).unwrap();

        let connection = UnderlayObserverInnerConnection::new(connection)?;
        let mut neighbor_expiry = tokio::time::interval(neighbor_timeout / 4);
        neighbor_expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Ok(Self {
            information_base: Default::default(),
            excluded_interfaces,
            connection: Some(connection),
            neighbor_timeout,
            neighbor_expiry,
            rt_messages: Some(messages_rx),
            updates_tx: Some(updates_tx),
            handle_rx: Some(handle_rx),
        })
    }

    #[instrument(level = "trace", target = "underlay_observer::connection" skip(cx))]
    fn poll_connection(&mut self, cx: &mut std::task::Context<'_>) {
        log::trace!(target: "underlay_observer::connection", "polling connection");
        if let Some(Poll::Ready(_)) = self.connection.as_mut().map(|c| c.poll_unpin(cx)) {
            let _ = self.connection.take();
            log::trace!(target: "underlay_observer::connection", "netlink_proto connection closed poll_connection done");
        }
    }

    #[instrument(level = "trace", target = "underlay_observer::connection" skip(cx))]
    fn poll_messages(&mut self, cx: &mut std::task::Context<'_>) {
        if let Some(rt_messages) = self.rt_messages.as_mut() {
            log::trace!(target: "underlay_observer::connection", "polling messages");
            'poll_messages: loop {
                match rt_messages.poll_next_unpin(cx) {
                    Poll::Ready(Some(message)) => {
                        match message.payload {
                            NetlinkPayload::Error(err_message) => {
                                log::error!(target: "underlay_observer::connection", "received an error message: {err_message:?}");
                            }
                            NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewLink(message)) => {
                                let _span = trace_span!(target: "underlay_observer::connection", "processing netlink message", ?message).entered();
                                if message.header.link_layer_type != LinkLayerType::Ether {
                                    log::debug!(target: "underlay_observer::connection", "interface with unsupported link layer type ignored: {:?}", message.header.link_layer_type);
                                    continue;
                                }

                                let interface_id = message.header.index;
                                let interface_id: NonZeroU32 = interface_id.try_into().unwrap();
                                let interface_id = InterfaceId::from(interface_id);
                                if self.excluded_interfaces.contains(&interface_id) {
                                    log::debug!(target: "underlay_observer::connection", "ignoring excluded interface: {interface_id:?}");
                                    continue;
                                }

                                log::trace!(target: "underlay_observer::connection", "processing information about link: {interface_id:?}");

                                let mut mac_addr = None;
                                let mut broadcast_addr = None;
                                let mut proto_down = false;
                                let mut link_state = None;

                                for attr in message.attributes.into_iter() {
                                    match attr {
                                        // TODO: maybe we need to react to changed attributes
                                        LinkAttribute::Address(addr) => {
                                            let addr = addr.try_into().expect("MAC should fit");
                                            mac_addr.replace(addr);
                                        }
                                        LinkAttribute::Broadcast(addr) => {
                                            let addr = addr.try_into().expect("MAC should fit");
                                            broadcast_addr.replace(addr);
                                        }
                                        // TODO: LinkAttribute::Mode(mode) => todo!(target: "underlay_observer::connection", "Handle link mode"),
                                        LinkAttribute::Carrier(1) => {}
                                        LinkAttribute::Carrier(carrier) => {
                                            log::warn!(target: "underlay_observer::connection", "Ignoring carrier {carrier} != 1")
                                        }
                                        LinkAttribute::ProtoDown(0) => {
                                            proto_down = false;
                                        }
                                        LinkAttribute::ProtoDown(_) => {
                                            proto_down = true;
                                        }
                                        LinkAttribute::OperState(state) => {
                                            link_state.replace(state);
                                        }
                                        LinkAttribute::AfSpecUnspec(af_specs) => {
                                            // check for IPv6 support
                                            let Some(af_specsv6) =
                                                af_specs.into_iter().find_map(|spec| {
                                                    if let AfSpecUnspec::Inet6(af_specsv6) = spec {
                                                        Some(af_specsv6)
                                                    } else {
                                                        None
                                                    }
                                                })
                                            else {
                                                log::debug!(target: "underlay_observer::connection", "ignoring interface not providing any IPv6 support: {interface_id:}");
                                                continue 'poll_messages;
                                            };

                                            let Some(conf) =
                                                af_specsv6.into_iter().find_map(|specv6| {
                                                    if let AfSpecInet6::DevConf(conf) = specv6 {
                                                        Some(conf)
                                                    } else {
                                                        None
                                                    }
                                                })
                                            else {
                                                log::debug!(target: "underlay_observer::connection", "ignoring interface not providing any IPv6 support: {interface_id:}");
                                                continue 'poll_messages;
                                            };

                                            if conf.disable_ipv6 != 0 {
                                                log::debug!(target: "underlay_observer::connection", "ignoring interface not providing any IPv6 support: {interface_id:}");
                                                continue 'poll_messages;
                                            }
                                        }
                                        _ => {}
                                    }
                                }

                                log::trace!(target: "underlay_observer::connection", "ProtoDown: {proto_down}, Link State: {link_state:?}");

                                let if_up = !proto_down
                                    && link_state.is_some_and(|state| state != State::Down);

                                if if_up {
                                    // register interface as up
                                    // and generate respective update

                                    let interface = Interface::new(
                                        interface_id,
                                        mac_addr
                                            .expect("MAC address should be supplied by rtnetlink"),
                                        broadcast_addr
                                            .expect("MAC address should be supplied by rtnetlink"),
                                    );
                                    log::debug!(target: "underlay_observer::connection", "Interface up: {interface:?}");

                                    if !self.information_base.interface_up(interface) {
                                        // don't generate InterfaceUp if interface is already known to be up
                                        tracing::trace!(
                                            target: "underlay_observer::connection",
                                            reason="Interface is already up",
                                            "Suppressing InterfaceUp event"
                                        );
                                        continue;
                                    }

                                    if self
                                        .updates_tx
                                        .as_mut()
                                        .unwrap()
                                        .send(UnderlayNeighborUpdate::InterfaceUp(interface_id))
                                        .is_err()
                                    {
                                        let _ = self.updates_tx.take();
                                        return;
                                    }
                                } else {
                                    // register interface as down
                                    // and generate respective updates for interface __and__ affected neighbors
                                    log::debug!(target: "underlay_observer::connection", "Interface down: {interface_id}");

                                    let Some(affected) =
                                        self.information_base.interface_down(&interface_id)
                                    else {
                                        // no neighbors affected
                                        log::debug!(target: "underlay_observer::connection", "Interface {interface_id} has no registered neighbors");
                                        continue;
                                    };

                                    if self
                                        .updates_tx
                                        .as_mut()
                                        .unwrap()
                                        .send(UnderlayNeighborUpdate::InterfaceDown(interface_id))
                                        .is_err()
                                    {
                                        let _ = self.updates_tx.take();
                                        return;
                                    }

                                    // queue updates of affected neighbors
                                    for affected in affected {
                                        if self
                                            .updates_tx
                                            .as_mut()
                                            .unwrap()
                                            .send(UnderlayNeighborUpdate::UnderlayNeighborDown(
                                                affected,
                                            ))
                                            .is_err()
                                        {
                                            let _ = self.updates_tx.take();
                                            return;
                                        }
                                    }
                                }
                            }

                            // ignore other messages but keep listening for new messages
                            _ => {}
                        }
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => return,
                }
            }
            let _ = self.rt_messages.take();
            log::trace!(target: "underlay_observer::connection", "no link updates from rt_messages left to handle poll_messages done");
        }
    }

    #[instrument(level = "trace", target = "underlay_observer::connection" skip(cx))]
    fn poll_handle(&mut self, cx: &mut std::task::Context<'_>) {
        if let Some(handle_rx) = self.handle_rx.as_mut() {
            log::trace!(target: "underlay_observer::connection", "polling UnderlayObserverHandle");
            loop {
                let request = handle_rx.poll_recv(cx);
                let _span =
                    trace_span!(target: "underlay_observer::connection", "processing handle request", ?request)
                        .entered();
                match request {
                    Poll::Ready(Some(UnderlayObserverHandleRequest::GetInformation {
                        ulnid,
                        response,
                    })) => {
                        let info = self.information_base.get_information(&ulnid);
                        let _ = response.send(info);
                    }
                    Poll::Ready(Some(
                        UnderlayObserverHandleRequest::RegisterUnderlayNeighbor {
                            neighbor,
                            response,
                        },
                    )) => {
                        let reg_info = self
                            .information_base
                            .register_neighbor(neighbor, tokio::time::Instant::now().into_std());
                        // don't send UnderlayNeighborUpdate: no use for routing
                        let _ = response.send(reg_info);
                    }
                    Poll::Ready(Some(
                        UnderlayObserverHandleRequest::UnregisterUnderlayNeighbor { ulnid },
                    )) => {
                        if self.information_base.unregister_neighbor(&ulnid).is_some() {
                            neighbor_down(&mut self.updates_tx, ulnid);
                        }
                    }
                    Poll::Ready(Some(UnderlayObserverHandleRequest::GetAvailable { response })) => {
                        let interfaces = self.information_base.get_available().copied().collect();
                        let _ = response.send(interfaces);
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => return,
                }
            }

            let _ = self.handle_rx.take();
            log::warn!(target: "underlay_observer::connection", "no requests from handle left poll_handle done");
        }
    }
}

impl UnderlayObserverConnection {
    /// Unregisters the neighbors that went silent.
    ///
    /// A spoofed sender is registered by its first valid message like any other neighbor.
    fn poll_neighbor_expiry(&mut self, cx: &mut std::task::Context<'_>) {
        while self.neighbor_expiry.poll_tick(cx).is_ready() {
            let now = tokio::time::Instant::now().into_std();
            for ulnid in self
                .information_base
                .collect_neighbors(now, self.neighbor_timeout)
            {
                neighbor_down(&mut self.updates_tx, ulnid);
            }
        }
    }
}

/// Publishes that `ulnid` is down, and drops `updates_tx` once nobody receives the updates.
fn neighbor_down(updates_tx: &mut Option<UnderlayNeighborUpdatesTx>, ulnid: UnderlayNeighborId) {
    if let Some(tx) = updates_tx
        && tx
            .send(UnderlayNeighborUpdate::UnderlayNeighborDown(ulnid))
            .is_err()
    {
        let _ = updates_tx.take();
    }
}

impl Future for UnderlayObserverConnection {
    type Output = ();

    #[instrument(level = "trace", target = "underlay_observer::connection" skip(cx))]
    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let pinned = self.get_mut();

        pinned.poll_handle(cx);
        pinned.poll_messages(cx);
        pinned.poll_neighbor_expiry(cx);
        pinned.poll_connection(cx);

        if pinned.updates_tx.is_none()
            || (pinned.rt_messages.is_none() && pinned.handle_rx.is_none())
        {
            log::trace!(target: "underlay_observer::connection", "poll done");
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

// TODO: unit tests
