//! Events for interaction with the fast forwarding functionality of KIRA.

use derive_more::derive::{
    Display,
    From,
};

use crate::domain::{
    KeySubnet,
    NodeIdSubnet,
    PathId,
    UnderlayNeighborId,
};

/// An update request to the fast forwarding functionality.
#[derive(Debug, Clone, Display, From)]
pub enum ForwardingTablesUpdate {
    /// Update request to the NodeIdForwardingTable.
    ///
    /// The NodeIdForwardingTable consists out of [NodeIdEntries](NodeIdEntry).
    NodeIdTableUpdate(NodeIdTableUpdate),
    /// Update request to the [PathId]-forwarding-table.
    ///
    /// The PathIdForwardingTable consists out of [PathIdEntries](PathIdEntry).
    PathIdTableUpdate(PathIdTableUpdate),
    /// Update request to the KeyTable used for key-based routing.
    ///
    /// The KeyTable consists out of [KeyEntries](KeyEntry), which partition the key space.
    KeyTableUpdate(KeyTableUpdate),
}

/// An update request to the KeyTable.
#[derive(Debug, Clone, Display, PartialEq, Eq)]
#[display("{_variant}: {_0}")]
pub enum KeyTableUpdate {
    /// Creates the given [KeyEntry] or replaces the entry with the same destination.
    Replace(KeyEntry),
    /// Removes the [KeyEntry] of the [KeySubnet].
    ///
    /// Should *not* fail if no entry of the [KeySubnet] exists.
    Remove(KeySubnet),
}

/// An entry in the KeyTable: packets to the KeyIPs of the `destination` are handled
/// according to the `action`.
#[derive(Debug, Clone, Display, PartialEq, Eq, Hash)]
#[display("{destination} => {action}")]
pub struct KeyEntry {
    /// The keys whose KeyIPs this entry applies to.
    pub destination: KeySubnet,
    /// How the packets are handled.
    pub action: KeyAction,
}

/// How packets to KeyIPs are handled.
#[derive(Debug, Clone, Display, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// Deliver the packets locally, as the node owns the keys.
    #[display("local")]
    Local,
    /// Forward the packets to an underlay neighbor, which is closer to the owner of the keys.
    #[display("{next_hop}")]
    Forward {
        /// [UnderlayNeighborId] of the next node to pass the packet to.
        next_hop: UnderlayNeighborId,
    },
    /// Encapsulate the packets to a contact, which is closer to the owner of the keys.
    ///
    /// The fields are the ones of the [NodeIdEncapsulationEntry] of the contact.
    #[display(
        "{next_hop} ({out_path_id}{})",
        second_path_id.as_ref().map(|id| format!(", {id}")).unwrap_or_default()
    )]
    Encapsulate {
        /// [PathId] of the first path segment, used for forwarding to the next hop.
        out_path_id: PathId,
        /// [PathId] of the second path segment, if the path is split into two segments.
        second_path_id: Option<PathId>,
        /// [UnderlayNeighborId] of the next underlay hop to forward the data packet to.
        next_hop: UnderlayNeighborId,
    },
}

impl KeyAction {
    /// The action reaching the same node as the [NodeIdEntry], whose destination is ignored.
    pub fn reaching(entry: &NodeIdEntry) -> Self {
        match entry {
            NodeIdEntry::Forward(NodeIdForwardingEntry { next_hop, .. }) => KeyAction::Forward {
                next_hop: *next_hop,
            },
            NodeIdEntry::Encapsulate(NodeIdEncapsulationEntry {
                out_path_id,
                second_path_id,
                next_hop,
                ..
            }) => KeyAction::Encapsulate {
                out_path_id: out_path_id.clone(),
                second_path_id: second_path_id.clone(),
                next_hop: *next_hop,
            },
        }
    }
}

/// An update request to the NodeIdForwardingTable.
#[derive(Debug, Clone, Display)]
#[display("{_variant}: {_0}")]
pub enum NodeIdTableUpdate {
    /// Creates the given [NodeIdEntry].
    ///
    /// Should fail if an entry with [destination](NodeIdEntry::destination) already exists.
    Create(NodeIdEntry),
    /// Updates the given [NodeIdEntry].
    ///
    /// Should fail if no entry with [destination](NodeIdEntry::destination) does exist yet.
    Update(NodeIdEntry),
    /// Creates the given [NodeIdEntry] if it doesn't exist yet, otherwise updates it.
    CreateOrUpdate(NodeIdEntry),
    /// Removes a [NodeIdEntry].
    ///
    /// Should *not* fail if no entry with [destination](NodeIdEntry::destination) exists.
    Remove(NodeIdSubnet),
}

/// An update request to the PathIdForwardingTable.
#[derive(Debug, Clone, Display)]
#[display("{_variant}: {_0}")]
pub enum PathIdTableUpdate {
    /// Creates the given [PathIdEntry].
    ///
    /// Should fail if an entry with [in_path_id](PathIdEntry::in_path_id) already exists.
    Create(PathIdEntry),
    /// Updates the given [PathIdEntry].
    ///
    /// Should fail if no entry with [in_path_id](PathIdEntry::in_path_id) does exist yet.
    Update(PathIdEntry),
    /// Creates the given [PathIdEntry] if it doesn't exist yet, otherwise updates it.
    CreateOrUpdate(PathIdEntry),
    /// Removes a [PathIdEntry].
    ///
    /// Should *not* fail if no entry with [in_path_id](PathIdEntry::in_path_id) exists.
    Remove(PathId),
}

/// An entry in the NodeIdTable identified by the destination/contacts [NodeIdSubnet].
#[derive(Debug, Clone, Display, PartialEq, Eq, Hash)]
pub enum NodeIdEntry {
    /// Forward the packets to a underlay neighbor.
    Forward(NodeIdForwardingEntry),
    /// Encapsulate packets with a [PathId].
    Encapsulate(NodeIdEncapsulationEntry),
}

impl NodeIdEntry {
    /// Destination of the [NodeIdEntry].
    pub fn destination(&self) -> &NodeIdSubnet {
        match self {
            Self::Forward(NodeIdForwardingEntry { destination, .. }) => destination,
            Self::Encapsulate(NodeIdEncapsulationEntry { destination, .. }) => destination,
        }
    }

    /// [PathId] that is used as temporary destination on encapsulation.
    pub fn out_path_id(&self) -> Option<&PathId> {
        match self {
            Self::Forward(_) => None,
            Self::Encapsulate(NodeIdEncapsulationEntry { out_path_id, .. }) => Some(out_path_id),
        }
    }

    /// [PathId] of the second path segment the packet is forwarded on after the first one.
    pub fn second_path_id(&self) -> Option<&PathId> {
        match self {
            Self::Forward(_) => None,
            Self::Encapsulate(NodeIdEncapsulationEntry { second_path_id, .. }) => {
                second_path_id.as_ref()
            }
        }
    }

    /// The next hop of a [NodeIdEntry].
    pub fn next_hop(&self) -> Option<UnderlayNeighborId> {
        match self {
            Self::Forward(NodeIdForwardingEntry { next_hop, .. }) => Some(*next_hop),
            Self::Encapsulate(_) => None,
        }
    }
}

/// An entry in the NodeIdTable for forwarding packets to a underlay neighbor.
#[derive(Debug, Clone, Display, PartialEq, Eq, Hash)]
#[display("{destination} => {next_hop}")]
pub struct NodeIdForwardingEntry {
    /// [NodeIdSubnet] of the contact this entry goes to.
    pub destination: NodeIdSubnet,
    /// [UnderlayNeighborId] of the next node to pass the data packet to.
    pub next_hop: UnderlayNeighborId,
}

/// An entry in the NodeIdTable for encapsulating packets to a contact.
#[derive(Debug, Clone, Display, PartialEq, Eq, Hash)]
#[display(
    "{destination} => {next_hop} ({out_path_id}{})",
    second_path_id.as_ref().map(|id| format!(", {id}")).unwrap_or_default()
)]
pub struct NodeIdEncapsulationEntry {
    /// [NodeIdSubnet] of the contact this entry goes to.
    pub destination: NodeIdSubnet,
    /// [PathId] of the first path segment, used for forwarding to the next hop.
    pub out_path_id: PathId,
    /// [PathId] of the second path segment, if the path to the contact is split into
    /// [two segments](crate::domain::PathSegments).
    ///
    /// It is the incoming [PathId] at the last node of the first path segment.
    pub second_path_id: Option<PathId>,
    /// [UnderlayNeighborId] of the next underlay hop to forward the data packet to.
    pub next_hop: UnderlayNeighborId,
}

/// An entry in the PathIdTable identified by incoming [PathId] (with current nodes
/// [NodeId](crate::domain::NodeId)).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Display)]
pub enum PathIdEntry {
    /// Forward packets to underlay neighbor.
    Forward(PathIdForwardingEntry),
    /// Decapsulate packets by removing the [PathId].
    Decapsulate(PathIdDecapsulationEntry),
}

impl PathIdEntry {
    /// Expected [PathId] destination on ingress.
    pub fn in_path_id(&self) -> &PathId {
        match self {
            Self::Forward(PathIdForwardingEntry { in_path_id, .. }) => in_path_id,
            Self::Decapsulate(PathIdDecapsulationEntry { in_path_id, .. }) => in_path_id,
        }
    }

    /// [PathId] that is used as temporary destination on encapsulation.
    pub fn out_path_id(&self) -> Option<&PathId> {
        match self {
            Self::Forward(PathIdForwardingEntry { out_path_id, .. }) => Some(out_path_id),
            Self::Decapsulate(_) => None,
        }
    }
}

/// An entry in the PathId-table for forwarding packets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Display)]
#[display("{in_path_id} => {out_path_id} ({next_hop})")]
pub struct PathIdForwardingEntry {
    /// [PathId] of incoming packages starting with the [NodeId](crate::domain::NodeId) of the current node.
    pub in_path_id: PathId,
    /// [PathId] of the outgoing packages (in_path_id will be replaced by this) not starting
    /// with the [NodeId](crate::domain::NodeId) of the current node.
    pub out_path_id: PathId,
    /// [UnderlayNeighborId] of the next underlay hop to forward the data packet to.
    pub next_hop: UnderlayNeighborId,
}

/// An entry in the PathIdTable for decapsulating packets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Display)]
#[display("{in_path_id} => None ({next_hop})")]
pub struct PathIdDecapsulationEntry {
    /// [PathId] of incoming packages starting with the [NodeId](crate::domain::NodeId) of the current node.
    pub in_path_id: PathId,
    /// [DecapsulationDestination] on where to forward the data packet to.
    pub next_hop: DecapsulationDestination,
}

/// Destination of [decapsulated](PathIdDecapsulationEntry) packets.
#[derive(Debug, Display, Eq, PartialEq, Clone, Hash)]
pub enum DecapsulationDestination {
    /// The final destination is the current node.
    ///
    /// This will abort any further forwarding and attempts
    /// to locally deliver the packet.
    ///
    /// # Note
    ///
    /// If *penultimate hop popping* is employed this
    /// entry is still required for successfully delivering
    /// packets of penultimate hops not employing the
    /// penultimate hop popping mechanism.
    #[display("local")]
    Local,
    /// [UnderlayNeighborId] of the next underlay hop to forward the data packet to.
    ///
    /// This is used if the forwarding layer is employing *penultimate hop popping*.
    /// *Penultimate hop popping* will decapsulate the packet the hop before reaching
    /// its final hop on the forwarding path.
    UnderlayNeighbor(UnderlayNeighborId),
}

impl KeyEntry {
    /// [PathId] that is used as temporary destination on encapsulation.
    pub fn out_path_id(&self) -> Option<&PathId> {
        self.action.out_path_id()
    }
}

impl KeyAction {
    /// [PathId] that is used as temporary destination on encapsulation.
    pub fn out_path_id(&self) -> Option<&PathId> {
        match &self {
            KeyAction::Encapsulate { out_path_id, .. } => Some(out_path_id),
            KeyAction::Local | KeyAction::Forward { .. } => None,
        }
    }
}
