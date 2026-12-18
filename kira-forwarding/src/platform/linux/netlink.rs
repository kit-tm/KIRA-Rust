//! Low level building blocks for managing the Linux kernel's routing.
//!
//! The implementation leverages the Netlink protocol[^nlproto].
//!
//! [NativeFwdTables]: crate::tables::native_tables::NativeFwdTables
//! [^nlproto]: See [`netlink(7)`](https://man7.org/linux/man-pages/man7/netlink.7.html)

use std::{
    net::Ipv6Addr,
    num::NonZeroU32,
};

use derive_more::derive::{
    Display,
    Error,
    From,
};
use futures::StreamExt;
use netlink_packet_core::{
    DefaultNla,
    ErrorMessage,
    NLM_F_ACK,
    NLM_F_APPEND,
    NLM_F_CREATE,
    NLM_F_DUMP,
    NLM_F_EXCL,
    NLM_F_REPLACE,
    NLM_F_REQUEST,
    NetlinkHeader,
    NetlinkMessage,
    NetlinkPayload,
};
use netlink_packet_netfilter::{
    NetfilterHeader,
    NetfilterMessage,
    NetfilterProtoFamily,
    NetfilterSubsystem,
    nftables::{
        ChainAttribute,
        ChainMessage,
        ChecksumFlags,
        Cmp,
        DataAttribute,
        ExpressionAttribute,
        Expressions,
        Hook,
        Immediate,
        InetHookNumber,
        ListAttribute,
        Lookup,
        Meta,
        MetaKey,
        NfTablesMessage,
        Operator,
        Payload,
        Register,
        RuleAttribute,
        RuleMessage,
        SetAttribute,
        SetElementAttribute,
        SetElementList,
        SetElementMessage,
        SetFlags,
        SetMessage,
        TableAttribute,
        TableMessage,
        Verdict,
        VerdictAttribute,
    },
    none::ControlMessage,
};
use netlink_packet_route::{
    AddressFamily,
    RouteNetlinkMessage,
    address::{
        AddressAttribute,
        AddressHeader,
        AddressMessage,
    },
    link::{
        AfSpecInet6,
        AfSpecUnspec,
        In6AddrGenMode,
        InfoData,
        InfoGre6,
        InfoKind,
        LinkAttribute,
        LinkFlags,
        LinkHeader,
        LinkInfo,
        LinkMessage,
    },
    route::{
        RouteAddress,
        RouteAttribute,
        RouteHeader,
        RouteIp6Tunnel,
        RouteLwEnCapType,
        RouteLwTunnelEncap,
        RouteMessage,
        RouteProtocol,
        RouteScope,
        RouteSeg6IpTunnel,
        RouteType,
        Seg6Header,
        Seg6Mode,
    },
};
use netlink_proto::{
    ConnectionHandle,
    ReplyExpectation,
    sys::SocketAddr,
};
pub use netlink_proto::{
    new_connection,
    sys::protocols::{
        NETLINK_NETFILTER,
        NETLINK_ROUTE,
    },
};

use crate::{
    domain::{
        InterfaceId,
        IpPrefixes,
        KeySubnet,
        NodeId,
        NodeIdSubnet,
        PathId,
    },
    underlay::UnderlayNeighborInformation,
};

#[derive(Debug, Clone)]
/// Manages links, addresses and routes using Netlink for the
/// [Native Forwarding Tables](crate::tables::native_tables).
///
/// Additionally a Netfilter Netlink component is required for realizing the Nftables rules
/// that manage the KIRA GRE encapsulation interface.
pub struct ForwardingNetlink {
    routes: RouteNetlink,
    handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
    handle_nfnetlink: ConnectionHandle<NetfilterMessage>,
    kira: InterfaceId,
    ip_prefixes: IpPrefixes,
}

impl std::ops::Deref for ForwardingNetlink {
    type Target = RouteNetlink;

    /// The routes and addresses that don't depend on the kind of encapsulation.
    fn deref(&self) -> &Self::Target {
        &self.routes
    }
}

#[derive(Debug, Clone)]
/// Manages the addresses and routes that are independent of the kind of encapsulation:
/// the NodeIPs of the node, routes to underlay neighbors and routes of PathIPs via underlay
/// neighbors.
pub struct RouteNetlink {
    handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
    ip_prefixes: IpPrefixes,
}

impl RouteNetlink {
    /// Creates a new [RouteNetlink] instance.
    ///
    /// NodeIPs and PathIPs are derived using the given `ip_prefixes`.
    pub fn new(
        handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
        ip_prefixes: IpPrefixes,
    ) -> Self {
        Self {
            handle_rtnetlink,
            ip_prefixes,
        }
    }

    /// Returns the prefixes used to derive NodeIPs and PathIPs.
    pub fn ip_prefixes(&self) -> &IpPrefixes {
        &self.ip_prefixes
    }

    /// Returns the handle of the route netlink connection.
    pub fn handle(&self) -> &ConnectionHandle<RouteNetlinkMessage> {
        &self.handle_rtnetlink
    }

    /// Encapsulates packets with a destination ip of `node_id` with an outer IPv6 header
    /// whose destination is the PathIP of the first of the given path `segments`.
    /// A Segment Routing Header ([RFC 8754]) carries the PathIPs of the following segments.
    ///
    /// The reduced encapsulation mode is used: the first segment is not repeated in the
    /// Segment Routing Header, which is omitted completely for a single segment.
    ///
    /// This rule is used for realizing an [NodeIdEncapsulationEntry] with SRv6.
    /// An existing rule is overwritten. The outgoing interface is `interface_id`; the packet
    /// is forwarded according to the route of the PathIP of the first segment, though.
    ///
    /// [NodeIdEncapsulationEntry]: crate::domain::NodeIdEncapsulationEntry
    /// [RFC 8754]: https://datatracker.ietf.org/doc/rfc8754/
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id, ?segments, interface=%interface_id)
    )]
    pub async fn replace_seg6_route(
        &self,
        node_id: &NodeIdSubnet,
        segments: &[&PathId],
        interface_id: InterfaceId,
    ) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);

        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut seg6 = Seg6Header::default();
        seg6.mode = Seg6Mode::Other(SEG6_IPTUN_MODE_ENCAP_RED);
        seg6.segments = segments
            .iter()
            .map(|path_id| self.ip_prefixes.path_ip(path_id))
            .collect();

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg.attributes = vec![
            RouteAttribute::Destination(RouteAddress::Inet6(node_ip)),
            RouteAttribute::Oif(interface_id.into()),
            RouteAttribute::EncapType(RouteLwEnCapType::Seg6),
            RouteAttribute::Encap(vec![RouteLwTunnelEncap::Seg6(RouteSeg6IpTunnel::Seg6(
                seg6,
            ))]),
        ];

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(target: "native_fwd_table::netlink", "seg6 route replaced: {node_id} segs {segments:?}");

        Ok(())
    }

    /// Stops [encapsulating](Self::replace_seg6_route) packets with destination `node_id`.
    ///
    /// Doesn't fail if the route doesn't exist (anymore).
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id)
    )]
    pub async fn delete_seg6_route(&self, node_id: &NodeIdSubnet) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);

        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(node_ip)));

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelRoute(rt_msg).into());

        // The kernel removes the routes via an interface once it goes down,
        // so the route may be gone already.
        request_ignoring(&self.handle_rtnetlink, msg, &[ESRCH]).await?;

        log::debug!(target: "native_fwd_table::netlink", "seg6 route deleted: {node_id}");

        Ok(())
    }

    /// Forwards packets with destination `path_ip` as if they where destined to `next_hop_ip`.
    ///
    /// This rule is used to determine to which underlay neighbor (`next_hop_ip`)
    /// a packet with a given [PathId] is forwarded.
    /// This rule is used in combination with the rule that replaces an incoming PathIP by
    /// `path_ip` (e.g. a [forwarding_rule]) to realize a [PathIdForwardingEntry].
    /// An existing rule is overwritten.
    ///
    /// [PathIdForwardingEntry]: crate::domain::PathIdForwardingEntry
    /// [forwarding_rule]: ForwardingNetlink::add_forwarding_rule
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%path_id, ?next_hop)
    )]
    pub async fn replace_via_route(
        &self,
        path_id: &PathId,
        next_hop: &UnderlayNeighborInformation,
    ) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: 128,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg.attributes = vec![
            RouteAttribute::Destination(RouteAddress::Inet6(self.ip_prefixes.path_ip(path_id))),
            RouteAttribute::Gateway(RouteAddress::Inet6(next_hop.ll_ipv6)),
            RouteAttribute::Oif(next_hop.interface_id.into()),
        ];

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(target: "native_fwd_table::netlink", "route replaced: {:?} via {}%{}", path_id, next_hop.ll_ipv6, next_hop.interface_id);

        Ok(())
    }

    /// Deletes the [via route] of `path_id`.
    ///
    /// Doesn't fail if the route doesn't exist (anymore), e.g. as its interface went down.
    ///
    /// [via route]: Self::replace_via_route
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%path_id)
    )]
    pub async fn delete_via_route(&self, path_id: &PathId) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: 128,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg.attributes = vec![RouteAttribute::Destination(RouteAddress::Inet6(
            self.ip_prefixes.path_ip(path_id),
        ))];

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelRoute(rt_msg).into());
        request_ignoring(&self.handle_rtnetlink, msg, &[ESRCH]).await?;

        log::debug!(target: "native_fwd_table::netlink", "route deleted: {path_id:?}");

        Ok(())
    }

    /// Forwards packets with destination `ip` to interface with name `interface_name` unchanged.
    ///
    /// This is used to realize [NodeIdForwardingEntry].
    ///
    /// [NodeIdForwardingEntry]: crate::domain::NodeIdForwardingEntry
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id, interface=%interface_id)
    )]
    pub async fn replace_neighbor_route(
        &self,
        node_id: &NodeIdSubnet,
        interface_id: InterfaceId,
    ) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);

        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(node_ip)));
        rt_msg
            .attributes
            .push(RouteAttribute::Oif(interface_id.into()));

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(target: "native_fwd_table::netlink", "route replaced: {} dev {}", node_ip, interface_id);

        Ok(())
    }

    /// Deletes a [neighbor route].
    ///
    /// Doesn't fail if the route doesn't exist (anymore).
    ///
    /// [neighbor route]: Self::replace_neighbor_route
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id, interface=%interface_id)
    )]
    pub async fn delete_neighbor_route(
        &self,
        node_id: &NodeIdSubnet,
        interface_id: InterfaceId,
    ) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);

        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(node_ip)));
        rt_msg
            .attributes
            .push(RouteAttribute::Oif(interface_id.into()));

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelRoute(rt_msg).into());

        // The kernel removes the routes via an interface once it goes down,
        // so the route may be gone already.
        request_ignoring(&self.handle_rtnetlink, msg, &[ESRCH]).await?;

        log::debug!(target: "native_fwd_table::netlink", "route deleted: {} dev {}", node_id, interface_id);

        Ok(())
    }

    /// Sends the route request and returns the first error in the responses.
    async fn request_route(&self, msg: NetlinkMessage<RouteNetlinkMessage>) -> Result<()> {
        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;
        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }
        Ok(())
    }

    /// Returns a route message for the KeyIPs of the `subnet` in the main routing table.
    fn key_route_message(&self, subnet: &KeySubnet, kind: RouteType) -> RouteMessage {
        let (key_ip, prefix_length) = self.ip_prefixes.key_ip_subnet(subnet);
        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            table: RouteHeader::RT_TABLE_MAIN,
            kind,
            scope: if kind == RouteType::Local {
                RouteScope::Host
            } else {
                RouteScope::Universe
            },
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(key_ip)));
        rt_msg
    }

    /// Delivers packets to the KeyIPs of the `subnet` locally.
    ///
    /// This is used to realize a [KeyEntry] with [KeyAction::Local]: a `local` route in the
    /// main routing table makes the kernel accept the packets for sockets bound to the
    /// unspecified address, although the addresses are not assigned to an interface.
    /// An existing route of the subnet is replaced.
    ///
    /// [KeyEntry]: crate::domain::KeyEntry
    /// [KeyAction::Local]: crate::domain::KeyAction::Local
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%subnet)
    )]
    pub async fn replace_key_local_route(&self, subnet: &KeySubnet) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut rt_msg = self.key_route_message(subnet, RouteType::Local);
        rt_msg
            .attributes
            .push(RouteAttribute::Oif(LOOPBACK_INTERFACE_INDEX));

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());
        self.request_route(msg).await?;

        log::debug!(target: "native_fwd_table::netlink", "key route replaced: local {subnet}");
        Ok(())
    }

    /// Forwards packets to the KeyIPs of the `subnet` to the underlay neighbor unchanged.
    ///
    /// This is used to realize a [KeyEntry] with [KeyAction::Forward].
    /// An existing route of the subnet is replaced.
    ///
    /// In contrast to a [neighbor route](Self::replace_neighbor_route), the link-local address
    /// of the neighbor is used as gateway: a KeyIP isn't assigned to any interface, so the
    /// neighbor wouldn't answer the neighbor solicitation for it.
    ///
    /// [KeyEntry]: crate::domain::KeyEntry
    /// [KeyAction::Forward]: crate::domain::KeyAction::Forward
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%subnet, ?next_hop)
    )]
    pub async fn replace_key_neighbor_route(
        &self,
        subnet: &KeySubnet,
        next_hop: &UnderlayNeighborInformation,
    ) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut rt_msg = self.key_route_message(subnet, RouteType::Unicast);
        rt_msg.attributes.extend([
            RouteAttribute::Gateway(RouteAddress::Inet6(next_hop.ll_ipv6)),
            RouteAttribute::Oif(next_hop.interface_id.into()),
        ]);

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());
        self.request_route(msg).await?;

        log::debug!(target: "native_fwd_table::netlink", "key route replaced: {subnet} via {}%{}", next_hop.ll_ipv6, next_hop.interface_id);
        Ok(())
    }

    /// Encapsulates packets to the KeyIPs of the `subnet` with SRv6,
    /// see [replace_seg6_route](Self::replace_seg6_route).
    ///
    /// This is used to realize a [KeyEntry] with [KeyAction::Encapsulate] with SRv6.
    /// An existing route of the subnet is replaced.
    ///
    /// [KeyEntry]: crate::domain::KeyEntry
    /// [KeyAction::Encapsulate]: crate::domain::KeyAction::Encapsulate
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%subnet, ?segments, interface=%interface_id)
    )]
    pub async fn replace_key_seg6_route(
        &self,
        subnet: &KeySubnet,
        segments: &[&PathId],
        interface_id: InterfaceId,
    ) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut seg6 = Seg6Header::default();
        seg6.mode = Seg6Mode::Other(SEG6_IPTUN_MODE_ENCAP_RED);
        seg6.segments = segments
            .iter()
            .map(|path_id| self.ip_prefixes.path_ip(path_id))
            .collect();

        let mut rt_msg = self.key_route_message(subnet, RouteType::Unicast);
        rt_msg.attributes.extend([
            RouteAttribute::Oif(interface_id.into()),
            RouteAttribute::EncapType(RouteLwEnCapType::Seg6),
            RouteAttribute::Encap(vec![RouteLwTunnelEncap::Seg6(RouteSeg6IpTunnel::Seg6(
                seg6,
            ))]),
        ]);

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewRoute(rt_msg).into());
        self.request_route(msg).await?;

        log::debug!(target: "native_fwd_table::netlink", "key seg6 route replaced: {subnet} segs {segments:?}");
        Ok(())
    }

    /// Deletes the route of the KeyIPs of the `subnet`, whatever kind of route it is.
    ///
    /// A missing route is ignored.
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%subnet)
    )]
    pub async fn delete_key_route(&self, subnet: &KeySubnet) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

        // the type is left unspecified to match routes of any type
        let rt_msg = self.key_route_message(subnet, RouteType::Unspec);

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelRoute(rt_msg).into());
        request_ignoring(&self.handle_rtnetlink, msg, &[ESRCH]).await?;

        log::debug!(target: "native_fwd_table::netlink", "key route deleted: {subnet}");
        Ok(())
    }

    /// Attaches the corresponding IPv6 address of `node_id` to the interface with name `interface`.
    ///
    /// The `node_id` usually is the root-id of KIRA instance running on the node.
    #[tracing::instrument(level = "trace", target = "native_fwd_table::netlink")]
    pub async fn attach_node_id_ip(
        &self,
        node_id: &NodeId,
        interface_id: InterfaceId,
    ) -> Result<()> {
        let node_ip = self.ip_prefixes.node_ip(node_id);

        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK;

        let mut rt_msg = AddressMessage::default();
        rt_msg.header = AddressHeader {
            family: AddressFamily::Inet6,
            prefix_len: 128,
            index: interface_id.into(),
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(AddressAttribute::Address(std::net::IpAddr::V6(node_ip)));

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewAddress(rt_msg).into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(target: "native_fwd_table::netlink", "added node-id ip to interface: {} dev {}", node_id, interface_id);

        Ok(())
    }
}

/// Handle of a route netlink connection, see [new_connection].
pub type RouteNetlinkHandle = ConnectionHandle<RouteNetlinkMessage>;
/// Handle of a netfilter netlink connection, see [new_connection].
pub type NetfilterNetlinkHandle = ConnectionHandle<NetfilterMessage>;

/// Default name for the [encap interface](create_encap_interface).
pub const KIRA_INTERFACE_NAME: &str = "kira";

const KIRA_TABLE: &str = "kira";
const KIRA_FORWARDMAP: &str = "forwardmap";

/// Interface index of the loopback interface, which is the same in every network namespace.
const LOOPBACK_INTERFACE_INDEX: u32 = 1;

/// Reduced SRv6 encapsulation mode (`SEG6_IPTUN_MODE_ENCAP_RED`, Linux >= 6.0).
const SEG6_IPTUN_MODE_ENCAP_RED: u32 = 3;

#[allow(non_upper_case_globals)]
const ICMPv6_PROTO: u8 = 0x3a;
/// NFLOG group of the packets with a PathIP the forwarding map has no entry for.
///
/// Network namespaces have their own NFLOG groups, so the constant is unique per node.
pub const DROP_NFLOG_GROUP: u16 = 19219;
/// Bytes of a dropped packet copied to the NFLOG message: the outer IPv6 header, the GRE
/// header and the inner IPv6 header.
pub(crate) const DROP_NFLOG_SNAPLEN: u32 = 128;
/// Maximum number of dropped packets per second logged to the NFLOG group (all flows).
const DROP_NFLOG_RATE: u64 = 50;
/// Burst of dropped packets logged to the NFLOG group.
const DROP_NFLOG_BURST: u32 = 20;
/// Netfilter verdicts
const NF_DROP: u32 = 0;
const NF_ACCEPT: u32 = 1;
const TYPE_IP6ADDR: u32 = 8;

#[derive(Debug, Display, Error, From)]
/// Error type used in [ForwardingNetlink].
pub enum ForwardingNetlinkError {
    /// Failed to deliver the RtNetlink message.
    #[display("Delivering the Netlink message failed: {_0}")]
    NetlinkNetlinkDeliveryFailure(netlink_proto::NetlinkProtoError),
    #[display("Received netlink error as response: {_0:?}")]
    /// The netlink socket responded with an [ErrorMessage] to the request.
    NetlinkResponseError(#[error(ignore)] ErrorMessage),
}

/// Result used by [ForwardingNetlink].
pub type Result<T> = std::result::Result<T, ForwardingNetlinkError>;

impl ForwardingNetlink {
    /// Creates a new [ForwardingNetlink] instance.
    ///
    /// As the interface name the [default name](KIRA_INTERFACE_NAME) is used.
    /// NodeIPs and PathIPs are derived using the given `ip_prefixes`.
    pub async fn new(
        handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
        handle_nfnetlink: ConnectionHandle<NetfilterMessage>,
        ip_prefixes: IpPrefixes,
    ) -> Result<Self> {
        // a previous instance (e.g., after a crash) may have left its state behind
        remove_forwarding_state(&handle_rtnetlink, &handle_nfnetlink, &ip_prefixes).await?;
        let kira = create_encap_interface(&handle_rtnetlink, KIRA_INTERFACE_NAME).await?;
        Self::with_kira_interface(handle_rtnetlink, handle_nfnetlink, kira, ip_prefixes).await
    }

    /// Creates a new [ForwardingNetlink] instance with the given interface.
    ///
    /// You must ensure that the supplied `kira` [InterfaceId] points to
    /// a valid encap interface. You can create one using [create_encap_interface].
    pub async fn with_kira_interface(
        handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
        handle_nfnetlink: ConnectionHandle<NetfilterMessage>,
        kira: InterfaceId,
        ip_prefixes: IpPrefixes,
    ) -> Result<Self> {
        create_initial_nft_rules(
            &handle_nfnetlink,
            KIRA_TABLE.to_string(),
            "hookin".to_string(),
            "forwarding".to_string(),
            KIRA_FORWARDMAP.to_string(),
            &ip_prefixes,
        )
        .await?;
        // without these rules, packets with an unknown PathIP are still not forwarded
        if let Err(err) = create_drop_nflog_nft_rules(
            &handle_nfnetlink,
            KIRA_TABLE.to_string(),
            "forwarding".to_string(),
            &ip_prefixes,
        )
        .await
        {
            log::warn!(
                target: "native_fwd_table::netlink",
                "No notification about packets with unknown PathIP (NFLOG rules failed): {err}"
            );
        }

        Ok(Self {
            routes: RouteNetlink::new(handle_rtnetlink.clone(), ip_prefixes),
            handle_rtnetlink,
            handle_nfnetlink,
            kira,
            ip_prefixes,
        })
    }

    /// Returns the prefixes used to derive NodeIPs and PathIPs.
    pub fn ip_prefixes(&self) -> &IpPrefixes {
        &self.ip_prefixes
    }

    /// Encapsulates packets with a destination ip of `node_id`
    /// using the encapsulation device `kira` and sets the new outer destination to `path_id`.
    ///
    /// This rule is used for realizing an [NodeIdEncapsulationEntry].
    /// An existing rule is overwritten.
    ///
    /// [NodeIdEncapsulationEntry]: crate::domain::NodeIdEncapsulationEntry
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id, out_path_id=%path_id)
    )]
    pub async fn replace_encap_route(
        &self,
        node_id: &NodeIdSubnet,
        path_id: &PathId,
    ) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);
        self.change_encap_route(node_ip, prefix_length, path_id, true)
            .await?;

        log::debug!(target: "native_fwd_table::netlink", "encap route replaced: {:?} encap {:?} ", node_id, path_id);

        Ok(())
    }

    /// Encapsulates packets to the KeyIPs of the `subnet` using the encapsulation device `kira`
    /// with the PathIP of `path_id` as outer destination.
    ///
    /// This is used to realize a [KeyEntry] with [KeyAction::Encapsulate] with GRE.
    /// An existing route of the subnet is replaced.
    ///
    /// [KeyEntry]: crate::domain::KeyEntry
    /// [KeyAction::Encapsulate]: crate::domain::KeyAction::Encapsulate
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%subnet, out_path_id=%path_id)
    )]
    pub async fn replace_key_encap_route(
        &self,
        subnet: &KeySubnet,
        path_id: &PathId,
    ) -> Result<()> {
        let (key_ip, prefix_length) = self.ip_prefixes.key_ip_subnet(subnet);
        self.change_encap_route(key_ip, prefix_length, path_id, true)
            .await?;

        log::debug!(target: "native_fwd_table::netlink", "key encap route replaced: {subnet} encap {path_id:?}");
        Ok(())
    }

    /// Stops encapsulating packets with destination `node_id`.
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%node_id,
        out_path_id=%path_id)
    )]
    pub async fn delete_encap_route(&self, node_id: &NodeIdSubnet, path_id: &PathId) -> Result<()> {
        let (node_ip, prefix_length) = self.ip_prefixes.node_ip_subnet(node_id);
        self.change_encap_route(node_ip, prefix_length, path_id, false)
            .await?;

        log::debug!(target: "native_fwd_table::netlink", "encap route deleted: {:?} encap {:?} ", node_id, path_id);

        Ok(())
    }

    /// Replaces (or deletes) the route that encapsulates packets destined to `destination`
    /// using the encapsulation device `kira` with the PathIP of `path_id` as outer destination.
    async fn change_encap_route(
        &self,
        destination: Ipv6Addr,
        prefix_length: u8,
        path_id: &PathId,
        replace: bool,
    ) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = if replace {
            NLM_F_REQUEST | NLM_F_CREATE | NLM_F_REPLACE | NLM_F_ACK
        } else {
            NLM_F_REQUEST | NLM_F_ACK
        };

        let mut rt_msg = RouteMessage::default();
        rt_msg.header = RouteHeader {
            address_family: AddressFamily::Inet6,
            destination_prefix_length: prefix_length,
            protocol: RouteProtocol::Static,
            ..rt_msg.header
        };
        rt_msg
            .attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(
                destination,
            )));
        rt_msg
            .attributes
            .push(RouteAttribute::Oif(self.kira.into()));
        rt_msg
            .attributes
            .push(RouteAttribute::EncapType(RouteLwEnCapType::Ip6));
        rt_msg
            .attributes
            .push(RouteAttribute::Encap(vec![RouteLwTunnelEncap::Ip6(
                RouteIp6Tunnel::Destination(self.ip_prefixes.path_ip(path_id)),
            )]));

        let payload = if replace {
            RouteNetlinkMessage::NewRoute(rt_msg)
        } else {
            RouteNetlinkMessage::DelRoute(rt_msg)
        };
        let msg = NetlinkMessage::new(nl_hdr, payload.into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        Ok(())
    }

    /// Adds a destination based forwarding rule.
    ///
    /// This rule forwards IPv6 packets destined to `from` using the new destination.
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%from, %to)
    )]
    pub async fn add_forwarding_rule(&self, from: Ipv6Addr, to: Ipv6Addr) -> Result<()> {
        let mut batch_begin = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchBegin,
        ));
        batch_begin.header.flags = NLM_F_REQUEST;

        let mut msg = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::NewSetElement(SetElementMessage {
                attributes: vec![
                    SetElementList::Table(KIRA_TABLE.to_string()),
                    SetElementList::Set(KIRA_FORWARDMAP.to_string()),
                    SetElementList::Elements(vec![ListAttribute::Element(vec![
                        SetElementAttribute::Key(DataAttribute::Value(from.octets().to_vec())),
                        SetElementAttribute::Data(DataAttribute::Value(to.octets().to_vec())),
                    ])]),
                ],
            }),
        ));
        msg.header.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_ACK;

        let mut batch_end = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchEnd,
        ));
        batch_end.header.flags = NLM_F_REQUEST;

        let batch = [
            (batch_begin, ReplyExpectation::NotExpected),
            (msg, ReplyExpectation::Expected),
            (batch_end, ReplyExpectation::NotExpected),
        ];
        let mut response = self
            .handle_nfnetlink
            .request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(
            target: "native_fwd_table::netlink",
            "command \"adding element to forwarding map {{\"{from}\" : \"{to}\"}}\" succeeded"
        );

        Ok(())
    }

    /// Updates an existing forwarding rule by first deleting it.
    ///
    /// See [Self::add_forwarding_rule] for more details.
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%from, %to)
    )]
    pub async fn update_forwarding_rule(&self, from: Ipv6Addr, to: Ipv6Addr) -> Result<()> {
        let mut batch_begin = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchBegin,
        ));
        batch_begin.header.flags = NLM_F_REQUEST;

        let mut msg_delete = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::DeleteSetElement(SetElementMessage {
                attributes: vec![
                    SetElementList::Table(KIRA_TABLE.to_string()),
                    SetElementList::Set(KIRA_FORWARDMAP.to_string()),
                    SetElementList::Elements(vec![ListAttribute::Element(vec![
                        SetElementAttribute::Key(DataAttribute::Value(from.octets().to_vec())),
                    ])]),
                ],
            }),
        ));
        msg_delete.header.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut msg_new = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::NewSetElement(SetElementMessage {
                attributes: vec![
                    SetElementList::Table(KIRA_TABLE.to_string()),
                    SetElementList::Set(KIRA_FORWARDMAP.to_string()),
                    SetElementList::Elements(vec![ListAttribute::Element(vec![
                        SetElementAttribute::Key(DataAttribute::Value(from.octets().to_vec())),
                        SetElementAttribute::Data(DataAttribute::Value(to.octets().to_vec())),
                    ])]),
                ],
            }),
        ));
        msg_new.header.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK;

        let mut batch_end = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchEnd,
        ));
        batch_end.header.flags = NLM_F_REQUEST;

        let batch = [
            (batch_begin, ReplyExpectation::NotExpected),
            (msg_delete, ReplyExpectation::Expected),
            (msg_new, ReplyExpectation::Expected),
            (batch_end, ReplyExpectation::NotExpected),
        ];
        let mut response = self
            .handle_nfnetlink
            .request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(
            target: "native_fwd_table::netlink",
            "command \"updating element to forwarding map {{\"{from}\" : \"{to}\"}}\" succeeded"
        );

        Ok(())
    }

    /// Deletes an existing forwarding rule.
    #[tracing::instrument(
        level = "trace",
        target = "native_fwd_table::netlink",
        skip_all,
        fields(%from)
    )]
    pub async fn delete_forwarding_rule(&self, from: Ipv6Addr) -> Result<()> {
        let mut batch_begin = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchBegin,
        ));
        batch_begin.header.flags = NLM_F_REQUEST;

        let mut msg = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::DeleteSetElement(SetElementMessage {
                attributes: vec![
                    SetElementList::Table(KIRA_TABLE.to_string()),
                    SetElementList::Set(KIRA_FORWARDMAP.to_string()),
                    SetElementList::Elements(vec![ListAttribute::Element(vec![
                        SetElementAttribute::Key(DataAttribute::Value(from.octets().to_vec())),
                    ])]),
                ],
            }),
        ));
        msg.header.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut batch_end = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            ControlMessage::BatchEnd,
        ));
        batch_end.header.flags = NLM_F_REQUEST;

        let batch = [
            (batch_begin, ReplyExpectation::NotExpected),
            (msg, ReplyExpectation::Expected),
            (batch_end, ReplyExpectation::NotExpected),
        ];
        let mut response = self
            .handle_nfnetlink
            .request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(
            target: "native_fwd_table::netlink",
            "command \"removing element to forwarding map {{\"{from}\" : \"???\"}}\" succeeded"
        );

        Ok(())
    }

    /// Deletes the encapsulation interface.
    ///
    /// This method consumes the struct because other methods rely on the interface
    /// to be present.
    #[tracing::instrument(level = "trace", target = "native_fwd_table::netlink", skip_all)]
    pub async fn delete_encap_interface(self) -> Result<()> {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

        let mut rt_msg = LinkMessage::default();
        rt_msg.header = LinkHeader {
            index: self.kira.into(),
            ..rt_msg.header
        };

        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelLink(rt_msg).into());

        let mut response = self.handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;

        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }

        log::debug!(target: "native_fwd_table::netlink", "deleted encap interface: {:?}", self.kira);

        Ok(())
    }
}

/// Error codes of netlink answers to delete requests for things that don't exist.
const ENOENT: i32 = -2;
const ESRCH: i32 = -3;
const ENODEV: i32 = -19;

/// Sends the request and checks the answers, ignoring the given error codes.
async fn request_ignoring<T>(
    handle: &ConnectionHandle<T>,
    msg: NetlinkMessage<T>,
    ignored_codes: &[i32],
) -> Result<()>
where
    T: std::fmt::Debug
        + netlink_packet_core::NetlinkSerializable
        + netlink_packet_core::NetlinkDeserializable
        + Clone
        + Send
        + 'static,
{
    let mut response = handle.request(msg, SocketAddr::new(0, 0))?;
    while let Some(response) = response.next().await {
        if let NetlinkPayload::Error(err) = response.payload
            && let Some(code) = err.code
            && !ignored_codes.contains(&code.get())
        {
            return Err(err.into());
        }
    }
    Ok(())
}

/// Removes the forwarding state of KIRA: the encapsulation interface (and the routes via it),
/// the nftables table and the routes kirad added into the NodeIP, PathIP and KeyIP prefixes.
///
/// It is used on shutdown and on startup, in case a previous instance (e.g., after a crash)
/// left its state behind. Missing parts are ignored.
#[tracing::instrument(level = "trace", target = "native_fwd_table::netlink", skip_all)]
pub async fn remove_forwarding_state(
    handle_rtnetlink: &ConnectionHandle<RouteNetlinkMessage>,
    handle_nfnetlink: &ConnectionHandle<NetfilterMessage>,
    ip_prefixes: &IpPrefixes,
) -> Result<()> {
    // encapsulation interface, deleted by name
    {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;
        let mut rt_msg = LinkMessage::default();
        rt_msg.attributes = vec![LinkAttribute::IfName(KIRA_INTERFACE_NAME.to_string())];
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelLink(rt_msg).into());
        request_ignoring(handle_rtnetlink, msg, &[ENODEV]).await?;
    }

    // nftables table with its chains, rules and forwarding map
    {
        let control = |message| {
            NetlinkMessage::from(NetfilterMessage::new(
                NetfilterHeader::new(
                    NetfilterProtoFamily::Unspec,
                    0,
                    u8::from(NetfilterSubsystem::NfTables) as _,
                ),
                message,
            ))
        };
        let mut delete_table = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::DeleteTable(TableMessage {
                attributes: vec![TableAttribute::Name(KIRA_TABLE.to_string())],
            }),
        ));
        delete_table.header.flags = NLM_F_REQUEST | NLM_F_ACK;
        let mut batch_begin = control(ControlMessage::BatchBegin);
        batch_begin.header.flags = NLM_F_REQUEST;
        let mut batch_end = control(ControlMessage::BatchEnd);
        batch_end.header.flags = NLM_F_REQUEST;
        let batch = [
            (batch_begin, ReplyExpectation::NotExpected),
            (delete_table, ReplyExpectation::Expected),
            (batch_end, ReplyExpectation::NotExpected),
        ];
        let mut response =
            handle_nfnetlink.request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;
        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload
                && let Some(code) = err.code
                && code.get() != ENOENT
            {
                return Err(err.into());
            }
        }
    }

    remove_routes(handle_rtnetlink, ip_prefixes).await?;

    log::debug!(target: "native_fwd_table::netlink", "removed KIRA's forwarding state");
    Ok(())
}

/// Removes the routes kirad added into the NodeIP, PathIP and KeyIP prefixes.
///
/// These are all static routes of the main routing table into these prefixes, no matter
/// which kind of encapsulation they use.
#[tracing::instrument(level = "trace", target = "native_fwd_table::netlink", skip_all)]
pub async fn remove_routes(
    handle_rtnetlink: &ConnectionHandle<RouteNetlinkMessage>,
    ip_prefixes: &IpPrefixes,
) -> Result<()> {
    let routes = {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_DUMP;
        let mut rt_msg = RouteMessage::default();
        rt_msg.header.address_family = AddressFamily::Inet6;
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::GetRoute(rt_msg).into());
        let mut response = handle_rtnetlink.request(msg, SocketAddr::new(0, 0))?;
        let prefixes = [
            ip_prefixes.node_ip_prefix().bits(),
            ip_prefixes.path_ip_prefix().bits(),
            ip_prefixes.key_ip_prefix().bits(),
        ];
        let mut routes = Vec::new();
        while let Some(response) = response.next().await {
            match response.payload {
                NetlinkPayload::Error(err) if err.code.is_some() => return Err(err.into()),
                NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewRoute(route))
                    if route.header.protocol == RouteProtocol::Static
                        && route.header.table == RouteHeader::RT_TABLE_MAIN
                        && route.attributes.iter().any(|attribute| {
                            matches!(
                                attribute,
                                RouteAttribute::Destination(RouteAddress::Inet6(destination))
                                    if prefixes.contains(&destination.segments()[0])
                            )
                        }) =>
                {
                    routes.push(route);
                }
                _ => {}
            }
        }
        routes
    };
    for route in routes {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::DelRoute(route).into());
        request_ignoring(handle_rtnetlink, msg, &[ESRCH]).await?;
    }

    Ok(())
}

/// Creates an interface for encapsulating and decapsulating
/// IPv6 packets using [GRE](https://datatracker.ietf.org/doc/rfc7676/).
///
/// This interface is expected to be fully managed by [ForwardingNetlink].
#[tracing::instrument(level = "trace", target = "native_fwd_table::netlink", skip(handle))]
pub async fn create_encap_interface(
    handle: &ConnectionHandle<RouteNetlinkMessage>,
    if_name: &str,
) -> Result<InterfaceId> {
    // create interface
    log::trace!(target: "native_fwd_table::netlink", "create encap interface {}", if_name);
    {
        let mut nl_hdr = NetlinkHeader::default();
        nl_hdr.flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_ACK | NLM_F_EXCL;

        let mut rt_msg = LinkMessage::default();
        rt_msg.header = LinkHeader {
            index: 0, // let the kernel decide on interface id
            ..rt_msg.header
        };
        rt_msg.attributes = vec![
            LinkAttribute::IfName(if_name.to_string()),
            LinkAttribute::LinkInfo(vec![
                LinkInfo::Kind(InfoKind::GreTun6),
                LinkInfo::Data(InfoData::GreTun6(vec![
                    InfoGre6::CollectMetadata, // externally managed (by Nftables)
                ])),
            ]),
        ];
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::NewLink(rt_msg).into());

        let mut response = handle.request(msg, SocketAddr::new(0, 0))?;
        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }
    }

    let mut nl_hdr = NetlinkHeader::default();
    nl_hdr.flags = NLM_F_REQUEST | NLM_F_ACK;

    log::trace!(target: "native_fwd_table::netlink", "obtain interface index of encap interface");
    // get interface index
    let kira = {
        let mut rt_msg = LinkMessage::default();
        rt_msg.header = LinkHeader { ..rt_msg.header };
        rt_msg.attributes = vec![LinkAttribute::IfName(if_name.to_string())];
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::GetLink(rt_msg).into());

        let mut response = handle.request(msg, SocketAddr::new(0, 0))?;

        let mut kira = None;
        while let Some(response) = response.next().await {
            match response.payload {
                NetlinkPayload::Error(err) => return Err(err.into()),
                NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewLink(LinkMessage {
                    header,
                    ..
                })) => {
                    kira.replace(InterfaceId(
                        NonZeroU32::new(header.index).expect("non zero interface id"),
                    ));
                }
                _ => {}
            }
        }
        kira.expect("request should yield interface id")
    };
    log::trace!(target: "native_fwd_table::netlink", "Obtained interface id of interface {}: {}", if_name, kira);

    log::trace!(target: "native_fwd_table::netlink", "disable address generation mode on interface");
    // disable address generation mode on interface
    {
        let mut rt_msg = LinkMessage::default();
        rt_msg.header = LinkHeader {
            index: kira.into(),
            ..rt_msg.header
        };
        rt_msg.attributes = vec![LinkAttribute::AfSpecUnspec(vec![AfSpecUnspec::Inet6(
            vec![AfSpecInet6::AddrGenMode(In6AddrGenMode::None)],
        )])];
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::SetLink(rt_msg).into());

        let mut response = handle.request(msg, SocketAddr::new(0, 0))?;
        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }
    }

    // set interface up
    {
        let mut rt_msg = LinkMessage::default();
        rt_msg.header = LinkHeader {
            index: kira.into(),
            flags: LinkFlags::Up,
            ..rt_msg.header
        };
        let msg = NetlinkMessage::new(nl_hdr, RouteNetlinkMessage::SetLink(rt_msg).into());

        let mut response = handle.request(msg, SocketAddr::new(0, 0))?;
        while let Some(response) = response.next().await {
            if let NetlinkPayload::Error(err) = response.payload {
                return Err(err.into());
            }
        }
    }

    log::debug!(target: "native_fwd_table::netlink", "created encap interface {}: {:?}", if_name, kira);

    Ok(kira)
}

async fn create_initial_nft_rules(
    handle_nfnetlink: &ConnectionHandle<NetfilterMessage>,
    table: String,
    hookin_chain: String,
    forwarding_chain: String,
    forwarding_map: String,
    ip_prefixes: &IpPrefixes,
) -> Result<()> {
    // Create table
    let create_new_table = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewTable(TableMessage {
            attributes: vec![TableAttribute::Name(table.clone())],
        }),
    ));

    // Create chains
    let mut create_hookin_chain = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewChain(ChainMessage {
            attributes: vec![
                ChainAttribute::Table(table.clone()),
                ChainAttribute::Name(hookin_chain.clone()),
                ChainAttribute::Policy(1), // accept
                ChainAttribute::Type("filter".to_string()),
                ChainAttribute::Hook(vec![
                    Hook::Number(InetHookNumber::PreRouting.into()),
                    Hook::Priority(-300i32 as _),
                ]),
            ],
        }),
    ));
    create_hookin_chain.header.flags |= NLM_F_CREATE;
    let mut create_forwarding_chain = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewChain(ChainMessage {
            attributes: vec![
                ChainAttribute::Table(table.clone()),
                ChainAttribute::Name(forwarding_chain.clone()),
            ],
        }),
    ));
    create_forwarding_chain.header.flags |= NLM_F_CREATE;

    // Forwarding map holds PathIP/NodeIP translation
    let mut create_forwarding_map = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewSet(SetMessage {
            attributes: vec![
                SetAttribute::Table(table.clone()),
                SetAttribute::Name(forwarding_map.clone()),
                SetAttribute::Flags(SetFlags::Map),
                SetAttribute::KeyType(TYPE_IP6ADDR),
                SetAttribute::KeyLen(size_of::<Ipv6Addr>() as _),
                SetAttribute::DataType(TYPE_IP6ADDR),
                SetAttribute::DataLen(size_of::<Ipv6Addr>() as _),
                SetAttribute::Id(1),
            ],
        }),
    ));
    create_forwarding_map.header.flags |= NLM_F_CREATE;

    fn filter_16_bit_prefix(prefix: u16) -> [ListAttribute<ExpressionAttribute>; 2] {
        [
            Expressions::Payload(vec![
                Payload::DestinationRegister(Register::Reg1),
                Payload::Base(1),    // start at IPv6 header
                Payload::Offset(24), // destination address
                Payload::Len(2),     // 16-bit prefix
            ])
            .into(),
            Expressions::Cmp(vec![
                Cmp::SourceRegister(Register::Reg1),
                Cmp::Op(Operator::Equal),
                Cmp::Data(DataAttribute::Value(prefix.to_be_bytes().to_vec())),
            ])
            .into(),
        ]
    }
    let goto_forwarding_chain = ListAttribute::from(Expressions::Immediate(vec![
        Immediate::DestinationRegister(Register::Verdict),
        Immediate::Data(DataAttribute::Verdict(vec![
            VerdictAttribute::Code(Verdict::Goto),
            VerdictAttribute::Chain(forwarding_chain.clone()),
        ])),
    ]));

    // Switch PathIP of packets
    // => ip6 daddr <PATH_IP_PREFIX> goto <FORWARDING_CHAIN>, e.g. fcaa::/16
    let mut hookin_rule_path_ip = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewRule(RuleMessage {
            attributes: vec![
                RuleAttribute::Table(table.clone()),
                RuleAttribute::Chain(hookin_chain.clone()),
                RuleAttribute::Expressions({
                    let mut expressions = Vec::with_capacity(3);
                    expressions.extend(filter_16_bit_prefix(ip_prefixes.path_ip_prefix().bits()));
                    expressions.push(goto_forwarding_chain.clone());
                    expressions
                }),
            ],
        }),
    ));
    hookin_rule_path_ip.header.flags |= NLM_F_CREATE | NLM_F_APPEND;

    // Switch NodeIP of packets (but don't disturbe not icmpv6)
    // => ip6 daddr <NODE_IP_PREFIX> meta l4proto != icmpv6 goto <FORWARDING_CHAIN>, e.g. fc00::/16
    let mut hookin_rule_node_ip = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewRule(RuleMessage {
            attributes: vec![
                RuleAttribute::Table(table.clone()),
                RuleAttribute::Chain(hookin_chain),
                RuleAttribute::Expressions({
                    let mut expressions = Vec::with_capacity(5);
                    expressions.extend(filter_16_bit_prefix(ip_prefixes.node_ip_prefix().bits()));
                    expressions.extend(vec![
                        // Don't forward ICMPv6
                        Expressions::Meta(vec![
                            Meta::Key(MetaKey::L4Proto),
                            Meta::DestinationRegister(Register::Reg1),
                        ])
                        .into(),
                        Expressions::Cmp(vec![
                            Cmp::SourceRegister(Register::Reg1),
                            Cmp::Op(Operator::NotEqual),
                            Cmp::Data(DataAttribute::Value(vec![ICMPv6_PROTO])),
                        ])
                        .into(),
                        goto_forwarding_chain,
                    ]);
                    expressions
                }),
            ],
        }),
    ));
    hookin_rule_node_ip.header.flags |= NLM_F_CREATE | NLM_F_APPEND;

    // => ip6 daddr set ip6 daddr map @<FORWARDING_MAP>
    let mut switch_dest_ip_rule = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
        NfTablesMessage::NewRule(RuleMessage {
            attributes: vec![
                RuleAttribute::Table(table),
                RuleAttribute::Chain(forwarding_chain),
                RuleAttribute::Expressions(vec![
                    // Safe full destination IPv6 in Reg1
                    Expressions::Payload(vec![
                        Payload::DestinationRegister(Register::Reg1),
                        Payload::Base(1),    // Start at IPv6 header
                        Payload::Offset(24), // Start of dest-addr
                        Payload::Len(size_of::<Ipv6Addr>() as _),
                    ])
                    .into(),
                    // Safe new IPv6 in Reg1
                    Expressions::Lookup(vec![
                        Lookup::SourceRegister(Register::Reg1),
                        Lookup::DestinationRegister(Register::Reg1),
                        Lookup::Set(forwarding_map),
                        Lookup::SetId(1),
                    ])
                    .into(),
                    // Update destination IPv6 (and checksum)
                    Expressions::Payload(vec![
                        Payload::SourceRegister(Register::Reg1),
                        Payload::Base(1),    // Start at IPv6 header
                        Payload::Offset(24), // Start of dest-addr
                        Payload::Len(size_of::<Ipv6Addr>() as _),
                        Payload::CsumFlags(ChecksumFlags::L4PseudoHeader), /* update checksum */
                    ])
                    .into(),
                    ListAttribute::Element(vec![ExpressionAttribute::Name("notrack".to_string())]),
                    // Packets with a rewritten PathIP must not reach the rules for missing
                    // entries (the end of the chain accepts them anyway)
                    verdict(NF_ACCEPT),
                ]),
            ],
        }),
    ));
    switch_dest_ip_rule.header.flags |= NLM_F_CREATE | NLM_F_APPEND;

    let batch_begin = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(
            NetfilterProtoFamily::Unspec,
            0,
            u8::from(NetfilterSubsystem::NfTables) as _,
        ),
        ControlMessage::BatchBegin,
    ));
    let batch_end = NetlinkMessage::from(NetfilterMessage::new(
        NetfilterHeader::new(
            NetfilterProtoFamily::Unspec,
            0,
            u8::from(NetfilterSubsystem::NfTables) as _,
        ),
        ControlMessage::BatchEnd,
    ));

    let mut batch = [
        (batch_begin, ReplyExpectation::NotExpected),
        (create_new_table, ReplyExpectation::Expected),
        (create_hookin_chain, ReplyExpectation::Expected),
        (create_forwarding_chain, ReplyExpectation::Expected),
        (create_forwarding_map, ReplyExpectation::Expected),
        (hookin_rule_path_ip, ReplyExpectation::Expected),
        (hookin_rule_node_ip, ReplyExpectation::Expected),
        (switch_dest_ip_rule, ReplyExpectation::Expected),
        (batch_end, ReplyExpectation::NotExpected),
    ];
    batch
        .iter_mut()
        .for_each(|(msg, _)| msg.header.flags |= NLM_F_REQUEST | NLM_F_ACK);
    // https://github.com/torvalds/linux/commit/bf2ac490d28c21a349e9eef81edc45320fca4a3c
    batch[0].0.header.flags ^= NLM_F_ACK;
    batch[batch.len() - 1].0.header.flags ^= NLM_F_ACK;

    let mut response =
        handle_nfnetlink.request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;
    while let Some(response) = response.next().await {
        if let NetlinkPayload::Error(err) = response.payload {
            return Err(err.into());
        }
    }

    log::debug!(
        target: "native_fwd_table::netlink",
        "KIRA's NfTables table created"
    );

    Ok(())
}

/// Immediate expression setting a netfilter verdict (e.g., [NF_ACCEPT]).
fn verdict(code: u32) -> ListAttribute<ExpressionAttribute> {
    Expressions::Immediate(vec![
        Immediate::DestinationRegister(Register::Verdict),
        Immediate::Data(DataAttribute::Verdict(vec![VerdictAttribute::Code(
            Verdict::Other(code),
        )])),
    ])
    .into()
}

/// Expressions matching packets whose destination address has the given 16 bit prefix.
fn match_16_bit_prefix(prefix: u16) -> [ListAttribute<ExpressionAttribute>; 2] {
    [
        Expressions::Payload(vec![
            Payload::DestinationRegister(Register::Reg1),
            Payload::Base(1),    // start at IPv6 header
            Payload::Offset(24), // destination address
            Payload::Len(2),     // 16-bit prefix
        ])
        .into(),
        Expressions::Cmp(vec![
            Cmp::SourceRegister(Register::Reg1),
            Cmp::Op(Operator::Equal),
            Cmp::Data(DataAttribute::Value(prefix.to_be_bytes().to_vec())),
        ])
        .into(),
    ]
}

/// Creates the rules for packets whose PathIP has no entry in the forwarding map (the
/// rewriting rule before accepts all other packets): they are logged to [DROP_NFLOG_GROUP]
/// (rate limited) and dropped, so that the routing tier can notify the node that used the
/// obsolete path.
///
/// => ip6 daddr <PATH_IP_PREFIX> limit rate <RATE>/second burst <BURST> packets
///    log group <GROUP> snaplen <SNAPLEN>
/// => ip6 daddr <PATH_IP_PREFIX> drop
async fn create_drop_nflog_nft_rules(
    handle_nfnetlink: &ConnectionHandle<NetfilterMessage>,
    table: String,
    forwarding_chain: String,
    ip_prefixes: &IpPrefixes,
) -> Result<()> {
    // attribute numbers of the kernel's nft_limit and nft_log expressions
    const NFTA_LIMIT_RATE: u16 = 1;
    const NFTA_LIMIT_UNIT: u16 = 2;
    const NFTA_LIMIT_BURST: u16 = 3;
    const NFTA_LIMIT_TYPE: u16 = 4;
    const NFT_LIMIT_PKTS: u32 = 0;
    const NFTA_LOG_GROUP: u16 = 1;
    const NFTA_LOG_SNAPLEN: u16 = 3;

    let path_ip_prefix = ip_prefixes.path_ip_prefix().bits();
    let limit = ListAttribute::from(Expressions::Other {
        expression_type: "limit".to_string(),
        attributes: vec![
            DefaultNla::new(NFTA_LIMIT_RATE, DROP_NFLOG_RATE.to_be_bytes().to_vec()),
            DefaultNla::new(NFTA_LIMIT_UNIT, 1u64.to_be_bytes().to_vec()), // per second
            DefaultNla::new(NFTA_LIMIT_BURST, DROP_NFLOG_BURST.to_be_bytes().to_vec()),
            DefaultNla::new(NFTA_LIMIT_TYPE, NFT_LIMIT_PKTS.to_be_bytes().to_vec()),
        ],
    });
    let log = ListAttribute::from(Expressions::Other {
        expression_type: "log".to_string(),
        attributes: vec![
            DefaultNla::new(NFTA_LOG_GROUP, DROP_NFLOG_GROUP.to_be_bytes().to_vec()),
            DefaultNla::new(NFTA_LOG_SNAPLEN, DROP_NFLOG_SNAPLEN.to_be_bytes().to_vec()),
        ],
    });
    let rule = |expressions: Vec<ListAttribute<ExpressionAttribute>>| {
        let mut message = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(NetfilterProtoFamily::IPv6, 0, 0),
            NfTablesMessage::NewRule(RuleMessage {
                attributes: vec![
                    RuleAttribute::Table(table.clone()),
                    RuleAttribute::Chain(forwarding_chain.clone()),
                    RuleAttribute::Expressions(expressions),
                ],
            }),
        ));
        message.header.flags |= NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_APPEND;
        message
    };
    let log_rule = rule({
        let mut expressions = match_16_bit_prefix(path_ip_prefix).to_vec();
        expressions.extend([limit, log]);
        expressions
    });
    let drop_rule = rule({
        let mut expressions = match_16_bit_prefix(path_ip_prefix).to_vec();
        expressions.push(verdict(NF_DROP));
        expressions
    });

    let control = |message| {
        let mut message = NetlinkMessage::from(NetfilterMessage::new(
            NetfilterHeader::new(
                NetfilterProtoFamily::Unspec,
                0,
                u8::from(NetfilterSubsystem::NfTables) as _,
            ),
            message,
        ));
        message.header.flags |= NLM_F_REQUEST;
        message
    };
    // both rules or none: without notification, the kernel reports the missing route
    let batch = [
        (
            control(ControlMessage::BatchBegin),
            ReplyExpectation::NotExpected,
        ),
        (log_rule, ReplyExpectation::Expected),
        (drop_rule, ReplyExpectation::Expected),
        (
            control(ControlMessage::BatchEnd),
            ReplyExpectation::NotExpected,
        ),
    ];
    let mut response =
        handle_nfnetlink.request_batch_with_expectation(batch, SocketAddr::new(0, 0))?;
    while let Some(response) = response.next().await {
        if let NetlinkPayload::Error(err) = response.payload {
            return Err(err.into());
        }
    }

    log::debug!(
        target: "native_fwd_table::netlink",
        "Packets with unknown PathIP are logged to NFLOG group {DROP_NFLOG_GROUP} and dropped"
    );
    Ok(())
}
