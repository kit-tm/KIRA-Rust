//! Serializable views of the routing state, which the northbound interface of a KIRA
//! routing daemon offers to local applications, e.g., the KeLLy topology discovery, and
//! for diagnostics.
//!
//! [NodeId]s and keys are encoded as hexadecimal strings.

use serde::{
    Deserialize,
    Serialize,
};

use crate::domain::{
    KeySubnet,
    KeyTarget,
    NodeId,
};

/// Serializes [NodeId]s as hexadecimal strings.
pub mod hex_id {
    use serde::{
        Deserialize,
        Deserializer,
        Serializer,
        de::Error,
    };

    use crate::domain::NodeId;

    pub fn serialize<S: Serializer>(id: &NodeId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NodeId, D::Error> {
        let hex = <&str>::deserialize(deserializer)?;
        parse(hex).map_err(D::Error::custom)
    }

    /// Parses a hexadecimal [NodeId], rejecting values that exceed its bits.
    pub fn parse(hex: &str) -> Result<NodeId, String> {
        let value = u128::from_str_radix(hex.trim(), 16).map_err(|e| format!("{hex}: {e}"))?;
        if value >> NodeId::BITS != 0 {
            return Err(format!("{hex} exceeds {} bits", NodeId::BITS));
        }
        Ok(NodeId::from(value))
    }
}

/// Serializes lists of [NodeId]s as lists of hexadecimal strings.
pub mod hex_ids {
    use serde::{
        Deserialize,
        Deserializer,
        Serializer,
        de::Error,
        ser::SerializeSeq,
    };

    use crate::domain::NodeId;

    pub fn serialize<S: Serializer>(ids: &[NodeId], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(ids.len()))?;
        for id in ids {
            seq.serialize_element(&id.to_string())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<NodeId>, D::Error> {
        Vec::<String>::deserialize(deserializer)?
            .iter()
            .map(|hex| super::hex_id::parse(hex).map_err(D::Error::custom))
            .collect()
    }
}

/// A [KeySubnet] in the control interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubnetView {
    /// The common prefix, the remaining bits are zero.
    #[serde(with = "hex_id")]
    pub prefix: NodeId,
    /// The length of the common prefix in bits.
    pub length: u8,
}

impl From<KeySubnet> for SubnetView {
    fn from(subnet: KeySubnet) -> Self {
        Self {
            prefix: *subnet.prefix(),
            length: subnet.length(),
        }
    }
}

impl From<SubnetView> for KeySubnet {
    fn from(view: SubnetView) -> Self {
        KeySubnet::new(view.prefix, view.length.min(NodeId::BITS))
    }
}

/// A contact of the routing table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactView {
    /// The [NodeId] of the contact.
    #[serde(with = "hex_id")]
    pub id: NodeId,
    /// Whether the contact is currently reachable via its path.
    pub valid: bool,
    /// Whether the contact is a direct underlay neighbor.
    pub uln: bool,
    /// The path from the node to the contact, starting with the underlay neighbor and ending
    /// with the contact, i.e., without the node itself. Empty if the contact has no path.
    #[serde(with = "hex_ids")]
    pub path: Vec<NodeId>,
}

/// A bucket of the routing table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketView {
    /// The index of the bucket, which is the length of the prefix its contacts share with
    /// the node, except for the last bucket.
    pub index: usize,
    /// The ranges of [NodeId]s the bucket is responsible for.
    ///
    /// Empty if they can't be determined, e.g., for a routing table with an acceleration
    /// factor larger than one.
    pub ranges: Vec<SubnetView>,
    /// Whether the bucket is full, i.e., nodes in its ranges may be missing.
    pub full: bool,
    /// The contacts of the bucket.
    pub contacts: Vec<ContactView>,
}

/// The routing table of the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingTableView {
    /// The [NodeId] of the node.
    #[serde(with = "hex_id")]
    pub root: NodeId,
    /// The size of the buckets (the system parameter *k*).
    pub bucket_size: usize,
    /// The buckets, ordered by their index. The last bucket contains the closest contacts.
    pub buckets: Vec<BucketView>,
    /// Contacts kept besides the buckets, e.g., underlay neighbors.
    pub protected: Vec<ContactView>,
}

/// The state of the link to an underlay neighbor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnderlayNeighborStateView {
    /// Only the underlay neighbor's messages were received so far.
    Tentative,
    /// The link works in both directions.
    Bidirectional,
}

/// An underlay neighbor of the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnderlayNeighborView {
    /// The [NodeId] of the underlay neighbor.
    #[serde(with = "hex_id")]
    pub id: NodeId,
    /// The index of the network interface the underlay neighbor is reached via.
    pub interface_id: u32,
    /// The connection to the underlay neighbor on the interface.
    pub connection_id: u32,
    /// The state of the link.
    pub state: UnderlayNeighborStateView,
}

/// The underlay neighbor table of the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnderlayNeighborTableView {
    /// The state sequence number of the node, which increases with every change of its
    /// underlay neighbors (and starts again after a restart).
    pub state_seq_nr: u32,
    /// The underlay neighbors, ordered by their [NodeId].
    pub neighbors: Vec<UnderlayNeighborView>,
}

/// A node of the vicinity graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VicinityNodeView {
    /// The [NodeId] of the node.
    #[serde(with = "hex_id")]
    pub id: NodeId,
    /// The number of hops from the root of the graph (this node) to the node, zero for the
    /// root itself. [None] if the node isn't connected to the root.
    pub distance: Option<usize>,
    /// The highest state sequence number of the node seen in messages, [None] for the root.
    pub observed_ssn: Option<u32>,
    /// The state sequence number up to which the underlay neighbors of the node are known,
    /// [None] if they weren't queried yet (and for the root).
    pub synced_ssn: Option<u32>,
    /// The underlay neighbors of the node in the graph, ordered by their [NodeId].
    #[serde(with = "hex_ids")]
    pub neighbors: Vec<NodeId>,
}

/// The vicinity graph of the node: the nodes within the vicinity radius and the links
/// between them, as known to the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VicinityGraphView {
    /// The [NodeId] of the node, the root of the graph.
    #[serde(with = "hex_id")]
    pub root: NodeId,
    /// The nodes of the graph including the root, ordered by their [NodeId].
    pub nodes: Vec<VicinityNodeView>,
}

/// Where packets to a key are routed, see [key_routing](crate::domain::key_routing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum KeyRouteView {
    /// The node owns the key.
    Local {
        /// The subnet of keys owned by the node containing the key.
        subnet: SubnetView,
    },
    /// The packets are forwarded to a contact, which is closer to the owner of the key.
    Via {
        subnet: SubnetView,
        #[serde(with = "hex_id")]
        contact: NodeId,
    },
    /// The node can't route packets to the key, e.g., because the contacts are unreachable.
    Unroutable,
}

impl KeyRouteView {
    /// Creates the view of a key's route.
    pub fn new(subnet: KeySubnet, target: KeyTarget) -> Self {
        match target {
            KeyTarget::Local => Self::Local {
                subnet: subnet.into(),
            },
            KeyTarget::Via(contact) => Self::Via {
                subnet: subnet.into(),
                contact,
            },
            KeyTarget::Unroutable => Self::Unroutable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_routes_are_json() {
        let key: NodeId = "0123456789abcdef0123456789ab".parse().unwrap();
        let route = KeyRouteView::new(KeySubnet::new(key, 4), KeyTarget::Via(key));
        let json = serde_json::to_string(&route).unwrap();
        assert_eq!(
            json,
            r#"{"target":"via","subnet":{"prefix":"0000000000000000000000000000","length":4},"contact":"0123456789abcdef0123456789ab"}"#
        );
        assert_eq!(serde_json::from_str::<KeyRouteView>(&json).unwrap(), route);
    }

    #[test]
    fn oversized_ids_are_rejected() {
        assert!(hex_id::parse("ffffffffffffffffffffffffffffff").is_err());
        assert!(hex_id::parse("xyz").is_err());
        assert_eq!(hex_id::parse("ff"), Ok(NodeId::from(0xff)));
    }
}
