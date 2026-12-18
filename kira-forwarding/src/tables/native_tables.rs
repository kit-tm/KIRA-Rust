//! Fast forwarding implementation utilizing the native routing of the Linux kernel.
//!
//! The main struct of this module is the [`NativeFwdTables`].

use std::{
    collections::HashMap,
    error::Error,
    fmt::Debug,
    future::Future,
};

use kira_r2kad::domain::UnderlayNeighborUpdate;
use netlink_packet_netfilter::NetfilterMessage;
use netlink_packet_route::RouteNetlinkMessage;
use netlink_proto::ConnectionHandle;
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{
    Level,
    Span,
    field,
};

use crate::{
    domain::{
        DecapsulationDestination,
        InterfaceId,
        IpPrefixes,
        KeyAction,
        KeyEntry,
        KeySubnet,
        NodeId,
        NodeIdEncapsulationEntry,
        NodeIdForwardingEntry,
        NodeIdSubnet,
        PathId,
        PathIdDecapsulationEntry,
        PathIdForwardingEntry,
        UnderlayNeighborId,
    },
    netlink::ForwardingNetlink,
    tables::{
        AsyncForwardingTables,
        AsyncKeyTable,
        AsyncNodeIdTable,
        AsyncPathIdTable,
        NodeIdEntry,
        PathIdEntry,
    },
    underlay::{
        UnderlayInformationProvider,
        UnderlayNeighborInformation,
    },
};

/// Native linux [AsyncForwardingTables] implementation backed by nftables and linux routing tables.
///
/// Also logs every change to the forwarding tables with log target `native_fwd_table`.
#[derive(Debug)]
pub struct NativeFwdTables<I> {
    root_id: NodeId,

    node_id_table: HashMap<NodeIdSubnet, NodeIdEntry>,
    path_id_table: HashMap<PathId, PathIdEntry>,
    key_table: HashMap<KeySubnet, KeyEntry>,

    netlink: ForwardingNetlink,
    interface_id_table: HashMap<UnderlayNeighborId, InterfaceId>,
    underlay_information_provider: I,
}

impl<I> NativeFwdTables<I> {
    /// Creates a native forwarding tables instance.
    ///
    /// The returned future is responsible for attaching IPv6s on upcoming interfaces.
    /// NodeIPs and PathIPs are derived using the given `ip_prefixes`.
    pub async fn new(
        root_id: NodeId,
        ip_prefixes: IpPrefixes,
        handle_rtnetlink: ConnectionHandle<RouteNetlinkMessage>,
        handle_nfnetlink: ConnectionHandle<NetfilterMessage>,
        underlay_information: I,
        mut underlay_updates: UnboundedReceiver<UnderlayNeighborUpdate>,
    ) -> (Self, impl Future<Output = ()> + 'static) {
        let netlink = ForwardingNetlink::new(handle_rtnetlink, handle_nfnetlink, ip_prefixes)
            .await
            .expect("KIRA interface should successfully be created");
        log::debug!(target: "native_fwd_table", "Loaded nftables successfully");

        let attaching_ips = {
            let netlink = netlink.clone();
            async move {
                while let Some(update) = underlay_updates.recv().await {
                    if let UnderlayNeighborUpdate::InterfaceUp(id) = update
                        && let Err(e) = netlink.attach_node_id_ip(&root_id, id).await
                    {
                        log::error!(target: "native_fwd_table", "Attaching to interface {id:?} failed: {e}");
                    }
                }
            }
        };

        (
            Self {
                root_id,
                netlink,
                node_id_table: Default::default(),
                path_id_table: Default::default(),
                key_table: Default::default(),
                interface_id_table: Default::default(),
                underlay_information_provider: underlay_information,
            },
            attaching_ips,
        )
    }
}

impl<I> NativeFwdTables<I> {
    /// Deletes the via route of `out_path_id`, the out PathId of an entry that was removed or
    /// replaced, once no entry uses it anymore.
    async fn release_via_route(
        &mut self,
        out_path_id: Option<PathId>,
    ) -> Result<(), error::FwdTableError> {
        match out_path_id {
            Some(out_path_id) if !self.uses_via_route(&out_path_id) => {
                Ok(self.netlink.delete_via_route(&out_path_id).await?)
            }
            _ => Ok(()),
        }
    }

    /// Forgets the interface of `next_hop`, the next hop of a NodeId entry that was removed or
    /// replaced, once no NodeId entry forwards to it anymore.
    fn release_interface_id(&mut self, next_hop: Option<UnderlayNeighborId>) {
        if let Some(next_hop) = next_hop
            && !self
                .node_id_table
                .values()
                .any(|entry| entry.next_hop() == Some(next_hop))
        {
            self.interface_id_table.remove(&next_hop);
        }
    }

    /// Whether an entry still forwards packets via the PathIP of `out_path_id`, whose route
    /// was set up by a NodeId or PathId entry.
    fn uses_via_route(&self, out_path_id: &PathId) -> bool {
        self.out_path_ids().any(|used| used == out_path_id)
    }

    /// The out PathIds of all entries: Each one forwards via the route to its PathIP.
    fn out_path_ids(&self) -> impl Iterator<Item = &PathId> {
        let node_ids = self
            .node_id_table
            .values()
            .filter_map(NodeIdEntry::out_path_id);
        let path_ids = self
            .path_id_table
            .values()
            .filter_map(PathIdEntry::out_path_id);
        let keys = self.key_table.values().filter_map(KeyEntry::out_path_id);
        node_ids.chain(path_ids).chain(keys)
    }
}

impl<I> Drop for NativeFwdTables<I> {
    fn drop(&mut self) {
        // TODO: cleanup interfaces and routes
    }
}

impl<I> AsyncNodeIdTable for NativeFwdTables<I>
where
    I: UnderlayInformationProvider<Information = UnderlayNeighborInformation> + Send + Debug,
    I::Error: Error + 'static,
{
    type Error = error::FwdTableError;

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(destination = %entry.destination(), out_path_id=field::Empty))]
    async fn create(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error> {
        _ne_record_out_path_id(&entry);

        let destination = entry.destination();
        if self.node_id_table.contains_key(destination) {
            //return Err(error::FwdTableError::EntryAlreadyExists(destination.to_string()));
            log::error!(target: "native_fwd_table", "entry already exists {entry:?}");
        }

        AsyncNodeIdTable::create_or_update(self, entry).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(destination = %entry.destination()))]
    async fn update(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error> {
        _ne_record_out_path_id(&entry);

        let destination = entry.destination();
        if !self.node_id_table.contains_key(destination) {
            //return Err(error::FwdTableError::EntryMissing(destination.to_string()));
            log::error!(target: "native_fwd_table", "entry missing {entry:?}");
        }

        AsyncNodeIdTable::create_or_update(self, entry).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(destination = %entry.destination(), out_path_id=field::Empty))]
    async fn create_or_update(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error> {
        _ne_record_out_path_id(&entry);

        let destination = entry.destination().clone();
        let prefix_length = destination.ipv6_subnet_prefix_length();

        let previous = self.node_id_table.get(&destination);
        if previous == Some(&entry) {
            return Ok(());
        }
        let replaced_out_path_id = previous.and_then(NodeIdEntry::out_path_id).cloned();
        let replaced_next_hop = previous.and_then(NodeIdEntry::next_hop);

        match &entry {
            NodeIdEntry::Forward(NodeIdForwardingEntry {
                destination,
                next_hop,
            }) => {
                log::trace!(target: "native_fwd_table", "Trying to replace neighbor route {destination} dst {next_hop:?}");
                let out_interface = self
                    .underlay_information_provider
                    .get_information(next_hop)
                    .await
                    .map_err(|e| error::FwdTableError::UnderlayInformationProviderErr(Box::new(e)))?
                    .ok_or_else(|| error::FwdTableError::UnknownUnderlayNeighborId(*next_hop))?
                    .interface_id;
                let _ = self.interface_id_table.insert(*next_hop, out_interface);

                self.netlink
                    .replace_neighbor_route(destination, out_interface)
                    .await?;
            }
            NodeIdEntry::Encapsulate(NodeIdEncapsulationEntry {
                destination,
                out_path_id,
                second_path_id,
                next_hop,
            }) => {
                // A second GRE header can't be added by the kernel (its tunnel devices
                // refuse nested encapsulation by the same device), so the routing tier has
                // to use a single path segment (PathSegmentation::OneSegment).
                if second_path_id.is_some() {
                    return Err(error::FwdTableError::UnsupportedSecondSegment(
                        entry.to_string(),
                    ));
                }
                // If the prefix length is != 128, a subnet route is configured.
                // This means that an already existing and configured path to a contact is used.
                // The via route to this contact is already configured.
                // To avoid unnecessary reconfiguration we don't configure the via route again.
                //
                // The next hop is resolved before any route is changed: it may have vanished
                // meanwhile, and a route installed without being recorded in the table
                // wouldn't be removed later (a black hole for the destination).
                let via = if prefix_length == 128 {
                    Some(
                        self.underlay_information_provider
                            .get_information(next_hop)
                            .await
                            .map_err(|e| {
                                error::FwdTableError::UnderlayInformationProviderErr(Box::new(e))
                            })?
                            .ok_or_else(|| {
                                error::FwdTableError::UnknownUnderlayNeighborId(*next_hop)
                            })?,
                    )
                } else {
                    None
                };

                log::trace!(target: "native_fwd_table", "Trying to replace encap route {destination:?} dst {out_path_id:?}");
                self.netlink
                    .replace_encap_route(destination, out_path_id)
                    .await?;

                if let Some(next_hop) = via {
                    log::trace!(target: "native_fwd_table", "Trying to replace route to {:?} via {:?}", out_path_id, next_hop);
                    self.netlink
                        .replace_via_route(out_path_id, &next_hop)
                        .await
                        .unwrap_or_else(|err|{log::error!(target: "native_fwd_table", "Failed to replace route to {:?} via {:?} error={}", out_path_id, next_hop, err)});
                }
            }
        }

        self.node_id_table.insert(destination, entry);
        self.release_interface_id(replaced_next_hop);
        self.release_via_route(replaced_out_path_id).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", skip(node_id), fields(destination=%node_id, out_path_id=field::Empty))]
    async fn remove(&mut self, node_id: &NodeIdSubnet) -> Result<Option<NodeIdEntry>, Self::Error> {
        // the entry is forgotten only once its routes are gone, so that a failed removal can
        // be repeated
        let Some(removed) = self.node_id_table.get(node_id).cloned() else {
            return Ok(None);
        };
        match &removed {
            NodeIdEntry::Forward(NodeIdForwardingEntry { next_hop, .. }) => {
                // only delete routes to subnets and not our neighbors
                if node_id.ipv6_subnet_prefix_length() != 128 {
                    log::trace!(target: "native_fwd_table", "Trying to delete neighbor route {node_id} dst {next_hop:?}");
                    let interface_id = *self
                        .interface_id_table
                        .get(next_hop)
                        .expect("interface id of underlay neighbor should be known");
                    self.netlink
                        .delete_neighbor_route(node_id, interface_id)
                        .await?;
                }
            }
            NodeIdEntry::Encapsulate(NodeIdEncapsulationEntry { out_path_id, .. }) => {
                log::trace!(target: "native_fwd_table", "Trying to delete encap route {node_id} dst {out_path_id:?}");
                self.netlink
                    .delete_encap_route(node_id, out_path_id)
                    .await?;
            }
        }
        self.node_id_table.remove(node_id);
        self.release_interface_id(removed.next_hop());
        self.release_via_route(removed.out_path_id().cloned())
            .await?;
        Ok(Some(removed))
    }
}

fn _ne_record_out_path_id(entry: &NodeIdEntry) {
    let span = Span::current();
    if span.is_disabled() {
        return;
    }

    if let Some(out_path_id) = entry.out_path_id() {
        span.record("out_path_id", format!("{out_path_id:X}"));
    }
}

impl<I> AsyncPathIdTable for NativeFwdTables<I>
where
    I: UnderlayInformationProvider<Information = UnderlayNeighborInformation> + Send + Debug,
    I::Error: Error + 'static,
{
    type Error = error::FwdTableError;

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(in_path_id = %entry.in_path_id(), out_path_id=field::Empty))]
    async fn create(&mut self, entry: PathIdEntry) -> Result<(), Self::Error> {
        _pe_record_out_path_id(&entry);

        let in_path_id = entry.in_path_id();
        if self.path_id_table.contains_key(in_path_id) {
            return Err(error::FwdTableError::EntryAlreadyExists(entry.to_string()));
        }

        AsyncPathIdTable::create_or_update(self, entry).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(in_path_id = %entry.in_path_id(), out_path_id=field::Empty))]
    async fn update(&mut self, entry: PathIdEntry) -> Result<(), Self::Error> {
        _pe_record_out_path_id(&entry);

        let in_path_id = entry.in_path_id();
        if self.path_id_table.contains_key(in_path_id) {
            AsyncPathIdTable::create_or_update(self, entry).await
        } else {
            Err(error::FwdTableError::EntryMissing(entry.to_string()))
        }
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(in_path_id = %entry.in_path_id(), out_path_id=field::Empty))]
    async fn create_or_update(&mut self, entry: PathIdEntry) -> Result<(), Self::Error> {
        _pe_record_out_path_id(&entry);

        let in_path_id = entry.in_path_id();
        let (out_ip, via) = match &entry {
            PathIdEntry::Decapsulate(PathIdDecapsulationEntry {
                next_hop: DecapsulationDestination::UnderlayNeighbor(ulnid),
                ..
            }) => {
                log::error!(target: "native_fwd_table", "Penultimate hop popping is currently not supported by the native forwarding tables: {entry:?}");
                (
                    self.underlay_information_provider
                        .get_information(ulnid)
                        .await
                        .map_err(|e| {
                            error::FwdTableError::UnderlayInformationProviderErr(Box::new(e))
                        })?
                        .ok_or_else(|| error::FwdTableError::UnknownUnderlayNeighborId(*ulnid))?
                        .ll_ipv6,
                    None,
                )
            }
            PathIdEntry::Decapsulate(PathIdDecapsulationEntry {
                next_hop: DecapsulationDestination::Local,
                ..
            }) => (self.netlink.ip_prefixes().node_ip(&self.root_id), None),
            PathIdEntry::Forward(PathIdForwardingEntry {
                out_path_id,
                next_hop,
                ..
            }) => {
                let next_hop = self
                    .underlay_information_provider
                    .get_information(next_hop)
                    .await
                    .map_err(|e| error::FwdTableError::UnderlayInformationProviderErr(Box::new(e)))?
                    .ok_or_else(|| error::FwdTableError::UnknownUnderlayNeighborId(*next_hop))?;
                (
                    self.netlink.ip_prefixes().path_ip(out_path_id),
                    Some((next_hop, out_path_id.clone())),
                )
            }
        };
        let in_ip = self.netlink.ip_prefixes().path_ip(in_path_id);

        let mut replaced_out_path_id = None;
        if let Some(old_entry) = self.path_id_table.get_mut(in_path_id) {
            if old_entry == &entry {
                return Ok(());
            }
            log::trace!(target: "native_fwd_table", "Trying to update entry in forwardmap from {old_entry:?} to {entry:?}");
            self.netlink.update_forwarding_rule(in_ip, out_ip).await?;
            replaced_out_path_id = old_entry.out_path_id().cloned();
            *old_entry = entry;
        } else {
            log::trace!(target: "native_fwd_table", "Trying to insert entry into forwardmap: {entry:?}");

            self.netlink.add_forwarding_rule(in_ip, out_ip).await?;
            self.path_id_table.insert(in_path_id.clone(), entry);
        }

        if let Some((next_hop, out_path_id)) = via {
            log::trace!(target: "native_fwd_table", "Trying to create via route: {out_ip:?} via {next_hop:?}");
            self.netlink
                .replace_via_route(&out_path_id, &next_hop)
                .await?;
        }
        self.release_via_route(replaced_out_path_id).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", skip(path_id), fields(in_path_id=%path_id))]
    async fn remove(&mut self, path_id: &PathId) -> Result<Option<PathIdEntry>, Self::Error> {
        let Some(removed) = self.path_id_table.get(path_id).cloned() else {
            return Ok(None);
        };
        let in_path_ip = self.netlink.ip_prefixes().path_ip(path_id);

        log::trace!(target: "native_fwd_table", "Trying to remove entry from forwardmap: {removed:?}");
        self.netlink.delete_forwarding_rule(in_path_ip).await?;
        self.path_id_table.remove(path_id);
        self.release_via_route(removed.out_path_id().cloned())
            .await?;
        Ok(Some(removed))
    }
}

fn _pe_record_out_path_id(entry: &PathIdEntry) {
    let span = Span::current();
    if span.is_disabled() {
        return;
    }

    if let Some(out_path_id) = entry.out_path_id() {
        span.record("out_path_id", format!("{out_path_id:X}"));
    }
}

impl<I> AsyncKeyTable for NativeFwdTables<I>
where
    I: UnderlayInformationProvider<Information = UnderlayNeighborInformation> + Send + Debug,
    I::Error: Error + 'static,
{
    type Error = error::FwdTableError;

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(%entry))]
    async fn replace(&mut self, entry: KeyEntry) -> Result<(), Self::Error> {
        let subnet = entry.destination;
        let previous = self.key_table.get(&subnet);
        if previous == Some(&entry) {
            return Ok(());
        }
        let replaced_out_path_id = previous.and_then(|previous| match &previous.action {
            KeyAction::Encapsulate { out_path_id, .. } => Some(out_path_id.clone()),
            KeyAction::Local | KeyAction::Forward { .. } => None,
        });
        // a local route can't be replaced by a unicast route and vice versa
        if previous.is_some_and(|previous| {
            (previous.action == KeyAction::Local) != (entry.action == KeyAction::Local)
        }) {
            self.netlink.delete_key_route(&subnet).await?;
        }

        match &entry.action {
            KeyAction::Local => self.netlink.replace_key_local_route(&subnet).await?,
            KeyAction::Forward { next_hop } => {
                let neighbor = self
                    .underlay_information_provider
                    .get_information(next_hop)
                    .await
                    .map_err(|e| error::FwdTableError::UnderlayInformationProviderErr(Box::new(e)))?
                    .ok_or_else(|| error::FwdTableError::UnknownUnderlayNeighborId(*next_hop))?;
                self.netlink
                    .replace_key_neighbor_route(&subnet, &neighbor)
                    .await?;
            }
            KeyAction::Encapsulate {
                out_path_id,
                second_path_id,
                ..
            } => {
                // see the NodeIdEntry: GRE can't carry a second segment
                if second_path_id.is_some() {
                    return Err(error::FwdTableError::UnsupportedSecondSegment(
                        entry.to_string(),
                    ));
                }
                // the route of the PathIP is set up by the NodeIdEntry of the same contact
                self.netlink
                    .replace_key_encap_route(&subnet, out_path_id)
                    .await?;
            }
        }

        self.key_table.insert(subnet, entry);
        self.release_via_route(replaced_out_path_id).await
    }

    #[tracing::instrument(level = Level::TRACE, target = "native_fwd_table", fields(%subnet))]
    async fn remove(&mut self, subnet: &KeySubnet) -> Result<Option<KeyEntry>, Self::Error> {
        let Some(removed) = self.key_table.get(subnet).cloned() else {
            return Ok(None);
        };
        self.netlink.delete_key_route(subnet).await?;
        self.key_table.remove(subnet);
        self.release_via_route(removed.out_path_id().cloned())
            .await?;
        Ok(Some(removed))
    }
}

impl<I> AsyncForwardingTables for NativeFwdTables<I>
where
    I: UnderlayInformationProvider<Information = UnderlayNeighborInformation> + Send + Debug,
    I::Error: Error + 'static,
{
}

#[allow(missing_docs)]
pub mod error {
    use derive_more::derive::{
        Display,
        Error,
    };
    use kira_r2kad::domain::UnderlayNeighborId;

    use crate::netlink::ForwardingNetlinkError;

    #[derive(Debug, Display, Error)]
    pub enum FwdTableError {
        #[display("Entry {_0} already exists")]
        EntryAlreadyExists(#[error(ignore)] String),
        #[display("Entry with id {_0} does not exist")]
        EntryMissing(#[error(ignore)] String),
        /// [UnderlayNeighborId] unknown.
        ///
        /// The common cause is an interface is down in the meantime.
        #[display("UnderlayNeighborId {_0} unknown")]
        UnknownUnderlayNeighborId(#[error(ignore)] UnderlayNeighborId),
        UnderlayInformationProviderErr(Box<dyn std::error::Error>),
        NetlinkErr(Box<ForwardingNetlinkError>),
        /// The entry uses a second path segment, which the GRE encapsulation can't carry.
        #[display("Second path segment is not supported with GRE encapsulation: {_0}")]
        UnsupportedSecondSegment(#[error(ignore)] String),
        /// Loading or managing the eBPF program of the SRv6 forwarding failed.
        #[cfg(feature = "srv6")]
        EbpfErr(Box<crate::ebpf::ForwardingEbpfError>),
    }

    #[cfg(feature = "srv6")]
    impl From<crate::ebpf::ForwardingEbpfError> for FwdTableError {
        fn from(ebpf_err: crate::ebpf::ForwardingEbpfError) -> Self {
            Self::EbpfErr(Box::new(ebpf_err))
        }
    }

    impl From<ForwardingNetlinkError> for FwdTableError {
        fn from(netlink_err: ForwardingNetlinkError) -> Self {
            Self::NetlinkErr(Box::new(netlink_err))
        }
    }
}
