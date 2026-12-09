//! KeLLy protocol messages, exchanged between `kellyd`s over UDP and encoded in CBOR.
//!
//! - [Message::QueryReq] is sent to the KeyIP of the target, i.e., key-based routing in
//!   KIRA's data plane delivers it to the node owning the target.
//! - All other messages, including the responses, are sent to the NodeIP of the receiver.

use std::collections::HashMap;

use kira_r2kad::domain::{
    KeySubnet,
    NodeId,
};
use serde::{
    Deserialize,
    Serialize,
};

/// Version of the message format.
pub const VERSION: u8 = 1;

/// Maximum size of an encoded message, which fits into a packet even with the
/// encapsulation of KIRA's data plane.
pub const MAX_MESSAGE_SIZE: usize = 1200;

/// Node degree and XOR sum of the [NodeId]s of the physical neighbors of a node.
///
/// They let the discovering node calculate links missing in the discovered topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkParams {
    /// The node these parameters belong to.
    pub node: NodeId,
    /// Number of physical neighbors.
    pub degree: u16,
    /// XOR of the [NodeId]s of all physical neighbors.
    pub neighbor_sum: NodeId,
    /// The state sequence number of the node in KIRA when the parameters were taken, which
    /// increases with every change of its underlay neighbors.
    ///
    /// Of the parameters passed on by other nodes, the highest version is the current one.
    /// As the number starts again after a restart, the parameters received from the node
    /// itself always replace the known ones.
    pub version: u32,
}

impl LinkParams {
    /// Calculates the parameters of the node with the given neighbors (version 0).
    pub fn of(node: NodeId, neighbors: &[NodeId]) -> Self {
        Self {
            node,
            degree: u16::try_from(neighbors.len()).unwrap_or(u16::MAX),
            neighbor_sum: xor_sum(neighbors),
            version: 0,
        }
    }

    /// The parameters with the given version.
    pub fn with_version(self, version: u32) -> Self {
        Self { version, ..self }
    }

    /// Stores the parameters in the map unless it holds a newer version of them.
    ///
    /// Returns if they were stored.
    pub fn store_newest(self, known: &mut HashMap<NodeId, LinkParams>) -> bool {
        match known.get(&self.node) {
            Some(current) if current.version > self.version => false,
            _ => {
                known.insert(self.node, self);
                true
            }
        }
    }
}

/// XOR of all [NodeId]s.
pub fn xor_sum<'a>(ids: impl IntoIterator<Item = &'a NodeId>) -> NodeId {
    ids.into_iter().fold(NodeId::ZERO, |sum, id| sum ^ *id)
}

/// A KeLLy protocol message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// Asks the owner of `target` for its routing table information.
    QueryReq {
        /// Identifies the query at the requester.
        query: u64,
        target: NodeId,
    },
    /// A part of the answer to a [Message::QueryReq].
    QueryRsp {
        query: u64,
        /// Index of this part, starting at 0.
        part: u16,
        /// Number of parts of the answer.
        parts: u16,
        /// Whether the responder owns the target according to its routing table.
        ///
        /// Then no node shares a longer prefix with the target than the responder.
        owner: bool,
        /// The ranges of the complete buckets of the responder: all nodes in them are known
        /// to it (only in the first part).
        ranges: Vec<KeySubnet>,
        /// The two nodes relaying topology updates of the responder's discovery range
        /// (only in the first part).
        relays: Vec<NodeId>,
        /// Paths to the contacts of the responder, starting at its underlay neighbors.
        paths: Vec<Vec<NodeId>>,
        /// Link parameters of the nodes in the discovery range known to the responder.
        params: Vec<LinkParams>,
    },
    /// The link parameters of the sender, sent to the nodes in its discovery range.
    NeighborInfo {
        params: LinkParams,
        /// Monitors registered at the sender with the remaining seconds of their lease.
        ///
        /// The nodes in the range forward topology updates to them as well, in case they
        /// select other relays than the monitors registered at.
        monitors: Vec<(NodeId, u32)>,
    },
    /// Confirms the reception of the [Message::NeighborInfo] with the version of its
    /// [LinkParams].
    NeighborInfoAck { version: u32 },
    /// Registers the sender as monitor of the topology changes in the receiver's range.
    MonitorRegister { lease_secs: u32 },
    /// Confirms a [Message::MonitorRegister].
    MonitorAck,
    /// The current underlay neighbors of the sender, sent to its relay.
    TopologyUpdate { seq: u64, neighbors: Vec<NodeId> },
    /// Confirms the reception of the [Message::TopologyUpdate] with the sequence number.
    TopologyUpdateAck { seq: u64 },
    /// A topology update of `origin`, forwarded by a relay to its monitors.
    TopologyNotify {
        origin: NodeId,
        seq: u64,
        neighbors: Vec<NodeId>,
    },
}

/// A [Message] with its sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub version: u8,
    /// The [NodeId] of the sending node, whose NodeIP answers are sent to.
    pub sender: NodeId,
    pub message: Message,
}

impl Envelope {
    pub fn new(sender: NodeId, message: Message) -> Self {
        Self {
            version: VERSION,
            sender,
            message,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_cbor::to_vec(self).expect("messages are serializable")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let envelope: Self = serde_cbor::from_slice(bytes).map_err(|e| e.to_string())?;
        if envelope.version != VERSION {
            return Err(format!("unsupported version {}", envelope.version));
        }
        Ok(envelope)
    }
}

/// The data of a [Message::QueryRsp] before splitting it into parts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueryAnswer {
    pub owner: bool,
    pub ranges: Vec<KeySubnet>,
    pub relays: Vec<NodeId>,
    pub paths: Vec<Vec<NodeId>>,
    pub params: Vec<LinkParams>,
}

impl QueryAnswer {
    /// Splits the answer into [Message::QueryRsp]s whose envelopes fit into
    /// [MAX_MESSAGE_SIZE].
    pub fn into_parts(self, sender: NodeId, query: u64) -> Vec<Message> {
        let mut parts: Vec<Message> = Vec::new();
        let new_part = |first: bool| Message::QueryRsp {
            query,
            part: 0,
            parts: 0,
            owner: self.owner,
            ranges: if first { self.ranges.clone() } else { vec![] },
            relays: if first { self.relays.clone() } else { vec![] },
            paths: vec![],
            params: vec![],
        };
        let size = |message: &Message| Envelope::new(sender, message.clone()).encode().len();

        let mut current = new_part(true);
        let mut empty = true;
        let items: Vec<Result<Vec<NodeId>, LinkParams>> = self
            .paths
            .into_iter()
            .map(Ok)
            .chain(self.params.into_iter().map(Err))
            .collect();
        for item in items {
            let add = |message: &mut Message| {
                if let Message::QueryRsp { paths, params, .. } = message {
                    match &item {
                        Ok(path) => paths.push(path.clone()),
                        Err(param) => params.push(*param),
                    }
                }
            };
            let mut candidate = current.clone();
            add(&mut candidate);
            if size(&candidate) <= MAX_MESSAGE_SIZE || empty {
                current = candidate;
            } else {
                parts.push(current);
                current = new_part(false);
                add(&mut current);
            }
            empty = false;
        }
        parts.push(current);

        let count = parts.len() as u16;
        for (index, part) in parts.iter_mut().enumerate() {
            if let Message::QueryRsp {
                part: number,
                parts: total,
                ..
            } = part
            {
                *number = index as u16;
                *total = count;
            }
        }
        parts
    }

    /// Adds a received part to the answer.
    pub fn merge(&mut self, part: Message) {
        if let Message::QueryRsp {
            owner,
            ranges,
            relays,
            paths,
            params,
            ..
        } = part
        {
            self.owner |= owner;
            self.ranges.extend(ranges);
            self.relays.extend(relays);
            self.paths.extend(paths);
            self.params.extend(params);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u128) -> NodeId {
        NodeId::from(value)
    }

    #[test]
    fn newest_link_params_win() {
        let mut known = HashMap::new();
        let old = LinkParams::of(id(1), &[id(2)]).with_version(1);
        let new = LinkParams::of(id(1), &[id(2), id(3)]).with_version(2);
        assert!(new.store_newest(&mut known));
        assert!(!old.store_newest(&mut known), "older version is ignored");
        assert_eq!(known[&id(1)], new);
        assert!(new.store_newest(&mut known), "same version is stored again");
        let other = LinkParams::of(id(4), &[id(1)]);
        assert!(other.store_newest(&mut known));
        assert_eq!(known.len(), 2);
    }

    #[test]
    fn envelope_round_trip() {
        let envelope = Envelope::new(
            id(7),
            Message::TopologyNotify {
                origin: id(1),
                seq: 3,
                neighbors: vec![id(2), NodeId::MAX],
            },
        );
        let bytes = envelope.encode();
        assert_eq!(Envelope::decode(&bytes), Ok(envelope));
        assert!(Envelope::decode(&bytes[1..]).is_err());
    }

    #[test]
    fn large_answers_are_split_and_merged() {
        let paths: Vec<Vec<NodeId>> = (0..200)
            .map(|i| (0..(i % 7 + 1)).map(|j| id(i * 1000 + j)).collect())
            .collect();
        let params: Vec<LinkParams> = (0..100)
            .map(|i| LinkParams::of(id(i), &[id(i + 1), id(i + 2)]))
            .collect();
        let answer = QueryAnswer {
            owner: true,
            ranges: vec![KeySubnet::new(id(5), 3)],
            relays: vec![id(1), id(2)],
            paths: paths.clone(),
            params: params.clone(),
        };
        let parts = answer.clone().into_parts(id(9), 42);
        assert!(parts.len() > 1);
        let mut merged = QueryAnswer::default();
        for part in parts {
            assert!(Envelope::new(id(9), part.clone()).encode().len() <= MAX_MESSAGE_SIZE);
            let Message::QueryRsp {
                query,
                parts: total,
                ..
            } = &part
            else {
                panic!("only responses");
            };
            assert_eq!(*query, 42);
            assert!(*total > 1);
            merged.merge(part);
        }
        assert_eq!(merged, answer);
    }

    #[test]
    fn link_params_xor_neighbors() {
        let params = LinkParams::of(id(1), &[id(0b1100), id(0b1010)]);
        assert_eq!(params.degree, 2);
        assert_eq!(params.neighbor_sum, id(0b0110));
    }
}
