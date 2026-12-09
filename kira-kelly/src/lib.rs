//! KeLLy: KIRA-enabled link-layer topology discovery.
//!
//! Implementation of the topology discovery of
//! P. Seehofer, R. Bless, H. Mahrt, M. Zitterbart: *Scalable and Efficient Link Layer
//! Topology Discovery for Autonomic Networks*, CNSM 2023.
//!
//! KeLLy discovers the link-layer topology of a KIRA network by querying the routing tables
//! of a small subset of the nodes:
//!
//! - The contacts of a routing table and the paths to them reveal nodes and links.
//! - Buckets that are not full are *complete*: they contain all nodes of their range of the
//!   ID space. Walking the ID space from one such *discovery range* to the next guarantees
//!   that all nodes are found ([kelly]).
//! - Links not on any path are calculated from the degrees of the nodes and the XOR sums of
//!   their neighbors' [NodeIds](kira_r2kad::domain::NodeId) ([link_completion]).
//! - Topology changes are sent to relays, which forward them to registered monitors.
//!
//! `kellyd` runs next to `kirad`, reads its routing state via the local control interface
//! and exchanges KeLLy's own messages over UDP. Queries are sent to KeyIPs, so that KIRA's
//! key-based routing delivers them to the node owning the queried identifier.

pub mod graph;
pub mod id_space;
pub mod kelly;
pub mod link_completion;
pub mod messages;
pub mod table;

#[cfg(test)]
mod sim;

pub use kelly::{
    Config,
    Destination,
    DiscoveryOptions,
    DiscoveryResult,
    Kelly,
    Transmit,
    UNTIL_COMPLETE,
};
