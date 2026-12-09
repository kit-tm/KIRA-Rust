//! The discovered link-layer topology.

use std::collections::{
    BTreeMap,
    BTreeSet,
};

use kira_r2kad::domain::NodeId;
use serde::{
    Deserialize,
    Serialize,
};

use crate::messages::xor_sum;

/// How a link became known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkOrigin {
    /// Part of a source route in a queried routing table.
    Discovered,
    /// Calculated from the link parameters of the nodes.
    Calculated,
    /// Reported by a topology update of an adjacent node.
    Reported,
}

/// An undirected graph of nodes and links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Topology {
    adjacency: BTreeMap<NodeId, BTreeMap<NodeId, LinkOrigin>>,
}

impl Topology {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_node(&mut self, node: NodeId) {
        self.adjacency.entry(node).or_default();
    }

    pub fn remove_node(&mut self, node: &NodeId) {
        if let Some(neighbors) = self.adjacency.remove(node) {
            for neighbor in neighbors.keys() {
                if let Some(links) = self.adjacency.get_mut(neighbor) {
                    links.remove(node);
                }
            }
        }
    }

    /// Adds the link, keeping the origin of an existing one. Returns if it is new.
    pub fn add_link(&mut self, a: NodeId, b: NodeId, origin: LinkOrigin) -> bool {
        if a == b {
            return false;
        }
        let new = !self.has_link(&a, &b);
        self.adjacency
            .entry(a)
            .or_default()
            .entry(b)
            .or_insert(origin);
        self.adjacency
            .entry(b)
            .or_default()
            .entry(a)
            .or_insert(origin);
        new
    }

    pub fn remove_link(&mut self, a: &NodeId, b: &NodeId) {
        if let Some(links) = self.adjacency.get_mut(a) {
            links.remove(b);
        }
        if let Some(links) = self.adjacency.get_mut(b) {
            links.remove(a);
        }
    }

    /// Adds the links along the path.
    pub fn add_path(&mut self, path: &[NodeId], origin: LinkOrigin) {
        for node in path {
            self.add_node(*node);
        }
        for link in path.windows(2) {
            self.add_link(link[0], link[1], origin);
        }
    }

    /// Replaces the links of the node by links to the given neighbors.
    pub fn set_neighbors(&mut self, node: NodeId, neighbors: &[NodeId], origin: LinkOrigin) {
        let current: Vec<NodeId> = self.neighbors(&node).collect();
        for neighbor in current {
            if !neighbors.contains(&neighbor) {
                self.remove_link(&node, &neighbor);
            }
        }
        self.add_node(node);
        for neighbor in neighbors {
            self.add_link(node, *neighbor, origin);
        }
    }

    /// Removes nodes without links, except the given one.
    pub fn remove_isolated(&mut self, except: &NodeId) -> Vec<NodeId> {
        let isolated: Vec<NodeId> = self
            .adjacency
            .iter()
            .filter(|(node, links)| links.is_empty() && *node != except)
            .map(|(node, _)| *node)
            .collect();
        for node in &isolated {
            self.adjacency.remove(node);
        }
        isolated
    }

    pub fn contains(&self, node: &NodeId) -> bool {
        self.adjacency.contains_key(node)
    }

    pub fn has_link(&self, a: &NodeId, b: &NodeId) -> bool {
        self.adjacency
            .get(a)
            .is_some_and(|links| links.contains_key(b))
    }

    pub fn neighbors(&self, node: &NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.adjacency
            .get(node)
            .into_iter()
            .flat_map(|links| links.keys().copied())
    }

    pub fn degree(&self, node: &NodeId) -> usize {
        self.adjacency.get(node).map_or(0, BTreeMap::len)
    }

    /// XOR of the [NodeId]s of the known neighbors.
    pub fn neighbor_sum(&self, node: &NodeId) -> NodeId {
        xor_sum(
            self.adjacency
                .get(node)
                .into_iter()
                .flat_map(|links| links.keys()),
        )
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeId> {
        self.adjacency.keys()
    }

    pub fn node_count(&self) -> usize {
        self.adjacency.len()
    }

    /// The links, each once with the lower [NodeId] first.
    pub fn links(&self) -> impl Iterator<Item = (NodeId, NodeId, LinkOrigin)> + '_ {
        self.adjacency.iter().flat_map(|(a, links)| {
            links
                .iter()
                .filter(move |(b, _)| a < *b)
                .map(move |(b, origin)| (*a, *b, *origin))
        })
    }

    pub fn link_count(&self) -> usize {
        self.adjacency.values().map(BTreeMap::len).sum::<usize>() / 2
    }

    /// Nodes within two hops of the node, without the node itself.
    pub fn two_hop_neighborhood(&self, node: &NodeId) -> BTreeSet<NodeId> {
        let mut result = BTreeSet::new();
        for neighbor in self.neighbors(node) {
            result.insert(neighbor);
            result.extend(self.neighbors(&neighbor));
        }
        result.remove(node);
        result
    }

    /// The topology in the Graph Modelling Language with NodeIds as labels.
    pub fn to_gml(&self) -> String {
        let index: BTreeMap<&NodeId, usize> = self
            .nodes()
            .enumerate()
            .map(|(i, node)| (node, i))
            .collect();
        let mut gml = String::from("graph [\n  directed 0\n");
        for (node, i) in &index {
            gml.push_str(&format!(
                "  node [\n    id {i}\n    label \"{node}\"\n  ]\n"
            ));
        }
        for (a, b, origin) in self.links() {
            gml.push_str(&format!(
                "  edge [\n    source {}\n    target {}\n    origin \"{}\"\n  ]\n",
                index[&a],
                index[&b],
                serde_json::to_value(origin)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            ));
        }
        gml.push_str("]\n");
        gml
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u128) -> NodeId {
        NodeId::from(value)
    }

    #[test]
    fn links_and_neighbors() {
        let mut topology = Topology::new();
        topology.add_path(&[id(1), id(2), id(3)], LinkOrigin::Discovered);
        assert!(topology.add_link(id(3), id(1), LinkOrigin::Calculated));
        assert!(!topology.add_link(id(1), id(2), LinkOrigin::Calculated));
        assert_eq!(topology.node_count(), 3);
        assert_eq!(topology.link_count(), 3);
        assert_eq!(topology.neighbor_sum(&id(1)), id(2) ^ id(3));
        let links: Vec<_> = topology.links().collect();
        assert!(links.contains(&(id(1), id(2), LinkOrigin::Discovered)));
        assert!(links.contains(&(id(1), id(3), LinkOrigin::Calculated)));

        topology.set_neighbors(id(2), &[id(3), id(4)], LinkOrigin::Reported);
        assert!(!topology.has_link(&id(1), &id(2)));
        assert!(topology.has_link(&id(2), &id(4)));
        topology.set_neighbors(id(4), &[], LinkOrigin::Reported);
        assert_eq!(topology.remove_isolated(&id(1)), vec![id(4)]);
        assert!(
            topology
                .to_gml()
                .contains("label \"0000000000000000000000000001\"")
        );
    }
}
