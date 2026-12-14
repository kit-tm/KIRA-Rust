//! What KeLLy derives from the routing table of a node.

use kira_r2kad::domain::{
    KeySubnet,
    NodeId,
    key_owner,
    northbound::RoutingTableView,
};

/// The information of a routing table relevant for KeLLy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    /// The [NodeId] of the node.
    pub root: NodeId,
    /// The bucket size of the routing table.
    pub bucket_size: usize,
    /// The *discovery range*: the ranges of the complete buckets, of which the node knows
    /// all nodes. These are the buckets that are not full and the last bucket.
    pub ranges: Vec<KeySubnet>,
    /// The largest subnet around the node covered by its discovery range.
    pub block: KeySubnet,
    /// All nodes the routing table knows, without the node itself.
    pub known: Vec<NodeId>,
    /// The paths to the valid contacts, starting at the underlay neighbors.
    pub paths: Vec<Vec<NodeId>>,
}

impl TableInfo {
    /// Analyzes the routing table.
    pub fn new(view: &RoutingTableView) -> Self {
        let root = view.root;
        let last = view.buckets.len().saturating_sub(1);
        // a bucket without determinable ranges can't be complete
        let complete = |index: usize| {
            let bucket = &view.buckets[index];
            !bucket.ranges.is_empty() && (index == last || !bucket.full)
        };

        let ranges: Vec<KeySubnet> = (0..view.buckets.len())
            .filter(|index| complete(*index))
            .flat_map(|index| {
                view.buckets[index]
                    .ranges
                    .iter()
                    .map(|r| KeySubnet::from(*r))
            })
            .collect();

        // the complete buckets right before the last one extend the block around the node
        let block = if view.buckets.is_empty() || !complete(last) {
            KeySubnet::new(root, NodeId::BITS)
        } else {
            let mut lowest = last;
            while lowest > 0 && complete(lowest - 1) {
                lowest -= 1;
            }
            let last_length = KeySubnet::from(view.buckets[last].ranges[0]).length();
            // bucket i < last has the prefix length i + 1, their union the length `lowest`
            KeySubnet::new(
                root,
                if lowest == last {
                    last_length
                } else {
                    lowest as u8
                },
            )
        };

        let contacts = view
            .buckets
            .iter()
            .flat_map(|bucket| bucket.contacts.iter())
            .chain(view.protected.iter());
        let mut known = Vec::new();
        let mut paths = Vec::new();
        for contact in contacts {
            if contact.id == root {
                continue;
            }
            known.push(contact.id);
            if contact.valid && !contact.path.is_empty() {
                paths.push(contact.path.clone());
            }
        }
        known.sort();
        known.dedup();

        Self {
            root,
            bucket_size: view.bucket_size,
            ranges,
            block,
            known,
            paths,
        }
    }

    /// An isolated node.
    pub fn isolated(root: NodeId) -> Self {
        Self {
            root,
            bucket_size: 0,
            ranges: vec![KeySubnet::ALL],
            block: KeySubnet::ALL,
            known: vec![],
            paths: vec![],
        }
    }

    /// Whether the node is in the discovery range.
    pub fn in_range(&self, node: &NodeId) -> bool {
        self.ranges.iter().any(|range| range.contains(node))
    }

    /// The known nodes in the discovery range.
    pub fn known_in_range(&self) -> impl Iterator<Item = &NodeId> {
        self.known.iter().filter(|node| self.in_range(node))
    }

    /// Whether the node owns the key according to its routing table.
    pub fn owns(&self, key: &NodeId) -> bool {
        key_owner(key, self.known.iter().chain(std::iter::once(&self.root))) == Some(self.root)
    }

    /// The two nodes relaying topology updates of the nodes in the block:
    /// the ones with the lowest [NodeId]s in it.
    ///
    /// All nodes of a block with the same contents select the same relays.
    pub fn relays(&self) -> Vec<NodeId> {
        let mut members: Vec<NodeId> = self
            .known
            .iter()
            .filter(|node| self.block.contains(node))
            .copied()
            .chain(std::iter::once(self.root))
            .collect();
        members.sort();
        members.truncate(2);
        members
    }
}

#[cfg(test)]
mod tests {
    use kira_r2kad::domain::northbound::{
        BucketView,
        ContactView,
        SubnetView,
    };

    use super::*;

    fn id(bits: &str) -> NodeId {
        let value = u128::from_str_radix(bits, 2).unwrap();
        NodeId::from(value << (NodeId::BITS as usize - bits.len()))
    }

    fn contact(node: NodeId) -> ContactView {
        ContactView {
            id: node,
            valid: true,
            uln: false,
            path: vec![node],
        }
    }

    fn bucket(root: NodeId, index: usize, last: usize, full: bool, nodes: &[NodeId]) -> BucketView {
        BucketView {
            index,
            ranges: vec![SubnetView::from(
                kira_r2kad::domain::key_routing::bucket_subnet(&root, index as u8, last as u8),
            )],
            full,
            contacts: nodes.iter().copied().map(contact).collect(),
        }
    }

    #[test]
    fn discovery_range_and_relays() {
        let root = id("0110");
        // bucket 0 (1...) full, bucket 1 (00...) not full, bucket 2 (010...) not full, last 011...
        let view = RoutingTableView {
            root,
            bucket_size: 2,
            buckets: vec![
                bucket(root, 0, 3, true, &[id("1"), id("11")]),
                bucket(root, 1, 3, false, &[id("001")]),
                bucket(root, 2, 3, false, &[id("0101")]),
                bucket(root, 3, 3, false, &[id("0111")]),
            ],
            protected: vec![],
        };
        let info = TableInfo::new(&view);
        assert_eq!(info.ranges.len(), 3);
        assert!(info.in_range(&id("0001")));
        assert!(!info.in_range(&id("1")));
        assert_eq!(info.block, KeySubnet::new(root, 1));
        assert_eq!(info.relays(), vec![id("001"), id("0101")]);
        assert!(info.owns(&id("01101")));
        assert!(!info.owns(&id("0111")));
        assert_eq!(info.paths.len(), 5);
        assert_eq!(info.known_in_range().count(), 3);
    }

    #[test]
    fn full_bucket_ends_the_block() {
        let root = id("0110");
        let view = RoutingTableView {
            root,
            bucket_size: 1,
            buckets: vec![
                bucket(root, 0, 2, false, &[]),
                bucket(root, 1, 2, true, &[id("0001")]),
                bucket(root, 2, 2, false, &[id("0111")]),
            ],
            protected: vec![],
        };
        let info = TableInfo::new(&view);
        assert_eq!(info.block, KeySubnet::new(root, 2));
        assert_eq!(info.relays(), vec![root, id("0111")]);
    }
}
