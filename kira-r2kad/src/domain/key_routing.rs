//! Key-based routing (KBR) in the data plane.
//!
//! Besides *exact* routing to NodeIPs, KIRA routes packets to *KeyIPs*
//! (see [IpPrefixes](crate::domain::IpPrefixes)): a key is an arbitrary 112-bit identifier and a
//! packet to a KeyIP is delivered to the node that [owns](key_owner) the key.
//!
//! # Owner of a key
//!
//! The owner of a key is the node whose [NodeId] is closest to the key by the XOR metric,
//! like in the overlay routing and the DHT of KIRA. It is unique.
//!
//! # Derived routes
//!
//! Every node derives a partition of the key space into [KeySubnet]s from its routing table
//! ([derive_key_routes]), so that the forwarding tier can use longest prefix matching.
//! The routes only use the *branches* of the node: the branch at depth `d` is the subnet of the
//! [NodeId]s sharing exactly the first `d` bits with the node, i.e., the bucket `d` for `d`
//! smaller than the index of the last bucket, and the subtrees of the last bucket's subnet
//! below that. The routing table tells which branches contain nodes: non-empty buckets have
//! contacts and the node knows all nodes of its last bucket.
//!
//! - Each non-empty branch is routed to a contact in it: every node in the branch is closer to
//!   all keys of the branch than the node itself.
//! - The keys left after the deepest non-empty branch are owned by the node, which delivers
//!   them locally.
//! - Where a branch contains no node, the XOR-closest node of its keys only depends on the
//!   later bits: the routes of the deeper branches and the node's own keys are *mirrored* into
//!   the empty branch.
//!
//! Every hop strictly decreases the XOR distance to the key, so the packet reaches the owner.
//! The contact of a branch is not necessarily the owner of the key, it only shares at least one
//! more bit with the key. Compared to splitting the last bucket's subnet exactly by the owners
//! of the keys, packets may take one or two more overlay hops, but the number of routes doesn't
//! grow with the bucket size: a node needs about one route per bit of the shared prefix length
//! of the nodes, plus the mirrored routes.
//!
//! ## Limits
//!
//! The keys owned by a node don't form a prefix if branches above its deepest non-empty
//! branch are empty: mirroring doubles the routes per empty branch, e.g., two nodes sharing a
//! long prefix beyond all others need routes for every combination of the bits in between.
//! A node therefore doesn't mirror more than [MAX_MIRRORED_ROUTES] routes into an empty branch:
//! packets to its keys are dropped ([KeyTarget::Unroutable]). With random [NodeId]s this is
//! rare (probability about 2<sup>-11</sup> per node).

use std::cmp::Ordering;

use derive_more::Display;

use crate::domain::NodeId;

const BITS: u8 = NodeId::BITS;
/// Mask of the bits of an identifier in a u128.
const ID_MASK: u128 = (1 << BITS) - 1;

/// Returns the bit at `depth` (counting from the most significant bit) of the identifier.
fn bit(id: u128, depth: u8) -> bool {
    (id >> (BITS - 1 - depth)) & 1 == 1
}

/// Returns the mask of the first `length` bits of an identifier.
fn prefix_mask(length: u8) -> u128 {
    if length == 0 {
        0
    } else {
        ((1u128 << length) - 1) << (BITS - length)
    }
}

/// Returns the length of the shared prefix of both identifiers.
pub fn shared_prefix_length(a: &NodeId, b: &NodeId) -> u8 {
    let xor = u128::from(*a) ^ u128::from(*b);
    // the identifier occupies the lowest BITS bits of the u128
    (xor.leading_zeros() - (u128::BITS - BITS as u32)).min(BITS as u32) as u8
}

/// A block of keys (or [NodeId]s) sharing a prefix of a given length.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[display("{prefix}/{length}")]
pub struct KeySubnet {
    prefix: NodeId,
    length: u8,
}

impl KeySubnet {
    /// The subnet of all keys.
    pub const ALL: KeySubnet = KeySubnet {
        prefix: NodeId::ZERO,
        length: 0,
    };

    /// Creates the subnet of the keys sharing the first `length` bits with `key`.
    ///
    /// # Panics
    ///
    /// If `length` is larger than [NodeId::BITS].
    pub fn new(key: NodeId, length: u8) -> Self {
        assert!(length <= BITS, "prefix length {length} exceeds {BITS} bits");
        Self {
            prefix: NodeId::from(u128::from(key) & prefix_mask(length)),
            length,
        }
    }

    /// The common prefix of the keys, the remaining bits are zero.
    ///
    /// This is also the lowest key of the subnet.
    pub fn prefix(&self) -> &NodeId {
        &self.prefix
    }

    /// The length of the common prefix.
    pub fn length(&self) -> u8 {
        self.length
    }

    /// Returns if the subnet contains the key.
    pub fn contains(&self, key: &NodeId) -> bool {
        u128::from(*key) & prefix_mask(self.length) == u128::from(self.prefix)
    }

    /// Returns if the subnet contains the other subnet completely.
    pub fn covers(&self, other: &KeySubnet) -> bool {
        self.length <= other.length && self.contains(&other.prefix)
    }

    /// The lowest key of the subnet.
    pub fn first(&self) -> NodeId {
        self.prefix
    }

    /// The highest key of the subnet.
    pub fn last(&self) -> NodeId {
        NodeId::from(u128::from(self.prefix) | (!prefix_mask(self.length) & ID_MASK))
    }

    /// Returns the number of keys in the subnet.
    pub fn size(&self) -> u128 {
        1u128 << (BITS - self.length)
    }

    /// Returns the half of the subnet whose next bit is `one`.
    ///
    /// # Panics
    ///
    /// If the subnet contains a single key.
    pub fn child(&self, one: bool) -> Self {
        assert!(self.length < BITS, "a single key has no children");
        let mut prefix = u128::from(self.prefix);
        if one {
            prefix |= 1 << (BITS - 1 - self.length);
        }
        Self {
            prefix: NodeId::from(prefix),
            length: self.length + 1,
        }
    }

    /// Returns the subnet with the bit at `depth` of its prefix inverted.
    fn mirrored(&self, depth: u8) -> Self {
        debug_assert!(depth < self.length, "bit {depth} is not part of {self}");
        Self {
            prefix: NodeId::from(u128::from(self.prefix) ^ (1 << (BITS - 1 - depth))),
            length: self.length,
        }
    }
}

/// Returns the subnet of [NodeId]s of the bucket `index` of the node `root`,
/// whose last bucket has the index `last` (with an acceleration factor of one).
///
/// The bucket `i < last` contains the nodes sharing exactly `i` bits with the root,
/// the last one all nodes sharing at least `last` bits.
pub fn bucket_subnet(root: &NodeId, index: u8, last: u8) -> KeySubnet {
    if index >= last {
        KeySubnet::new(*root, last)
    } else {
        branch_subnet(root, index)
    }
}

/// Compares the nodes `a` and `b` by their claim to own the `key`:
/// the node closer to the key by the XOR metric is less.
pub fn compare_owner_claims(key: &NodeId, a: &NodeId, b: &NodeId) -> Ordering {
    let key = u128::from(*key);
    (u128::from(*a) ^ key).cmp(&(u128::from(*b) ^ key))
}

/// Returns the owner of the `key` among the given nodes:
/// the node closest to the key by the XOR metric.
///
/// Returns [None] if no node is given.
pub fn key_owner<'a>(key: &NodeId, nodes: impl IntoIterator<Item = &'a NodeId>) -> Option<NodeId> {
    nodes
        .into_iter()
        .min_by(|a, b| compare_owner_claims(key, a, b))
        .copied()
}

/// Maximum number of routes that are mirrored into an empty branch (see [Limits](self#limits)).
pub const MAX_MIRRORED_ROUTES: usize = 4096;

/// Where packets to the keys of a [KeySubnet] are sent.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum KeyTarget {
    /// The node owns the keys and delivers the packets locally.
    #[display("local")]
    Local,
    /// The packets are forwarded to the contact, which is closer to the keys.
    #[display("via {_0}")]
    Via(NodeId),
    /// The packets are dropped: the contacts closer to the keys are currently unreachable or
    /// the keys exceed the [limits](self#limits).
    #[display("unroutable")]
    Unroutable,
}

/// What a node knows about one of its [branches](self#derived-routes),
/// i.e., about the nodes sharing exactly the first `d` bits with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Branch {
    /// Whether any node of the branch is known.
    pub present: bool,
    /// The contact of the branch packets are forwarded to,
    /// [None] if none of them is reachable.
    pub via: Option<NodeId>,
}

impl Branch {
    /// A branch without any known node.
    pub const EMPTY: Branch = Branch {
        present: false,
        via: None,
    };

    /// A branch whose packets are forwarded via the contact.
    pub fn via(contact: NodeId) -> Self {
        Self {
            present: true,
            via: Some(contact),
        }
    }
}

/// Returns the branch at `depth` of the node `root`:
/// the subnet of the [NodeId]s sharing exactly the first `depth` bits with it.
///
/// # Panics
///
/// If `depth` isn't smaller than [NodeId::BITS].
pub fn branch_subnet(root: &NodeId, depth: u8) -> KeySubnet {
    KeySubnet::new(*root, depth).child(!bit(u128::from(*root), depth))
}

/// Derives the partition of the key space into [KeySubnet]s and their [KeyTarget]s
/// for the node `root`.
///
/// `branches[d]` describes the [branch](branch_subnet) at depth `d`, missing ones are empty.
///
/// The returned subnets don't overlap and cover all keys.
///
/// # Panics
///
/// If there are more branches than bits of a [NodeId].
pub fn derive_key_routes(root: NodeId, branches: &[Branch]) -> Vec<(KeySubnet, KeyTarget)> {
    assert!(
        branches.len() <= BITS as usize,
        "{} branches exceed the {BITS} bits of a NodeId",
        branches.len()
    );
    // the routes of the keys sharing the first `depth` bits with the root, from the bottom up
    let mut routes = vec![(KeySubnet::new(root, BITS), KeyTarget::Local)];
    for depth in (0..BITS).rev() {
        let branch = branches.get(depth as usize).copied().unwrap_or_default();
        let subnet = branch_subnet(&root, depth);
        if branch.present {
            routes.push((
                subnet,
                branch.via.map_or(KeyTarget::Unroutable, KeyTarget::Via),
            ));
        } else if let [(_, target)] = routes[..] {
            // all keys of the deeper levels have the same target, which the empty branch shares
            routes = vec![(KeySubnet::new(root, depth), target)];
        } else if routes.len() <= MAX_MIRRORED_ROUTES {
            // the XOR-closest node of a key in the empty branch is the one of the key with the
            // bit at `depth` inverted, as all nodes have the root's bit there
            let mirrored: Vec<_> = routes
                .iter()
                .map(|(subnet, target)| (subnet.mirrored(depth), *target))
                .collect();
            routes.extend(mirrored);
        } else {
            routes.push((subnet, KeyTarget::Unroutable));
        }
    }
    routes
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rand::{
        RngExt as _,
        SeedableRng,
        rngs::StdRng,
    };

    use super::*;

    fn id(bits: &str) -> NodeId {
        // left aligned binary representation, the remaining bits are zero
        let value = u128::from_str_radix(bits, 2).unwrap();
        NodeId::from(value << (BITS as usize - bits.len()))
    }

    /// The route of the longest subnet containing the key.
    fn lookup(routes: &[(KeySubnet, KeyTarget)], key: &NodeId) -> KeyTarget {
        routes
            .iter()
            .filter(|(subnet, _)| subnet.contains(key))
            .max_by_key(|(subnet, _)| subnet.length())
            .map(|(_, target)| *target)
            .expect("routes cover all keys")
    }

    fn assert_partition(routes: &[(KeySubnet, KeyTarget)]) {
        let mut subnets: Vec<_> = routes.iter().map(|(subnet, _)| *subnet).collect();
        subnets.sort_by_key(|subnet| u128::from(subnet.first()));
        let mut next = 0u128;
        for subnet in subnets {
            assert_eq!(
                u128::from(subnet.first()),
                next,
                "gap or overlap at {subnet}"
            );
            next = u128::from(subnet.last()) + 1;
        }
        assert_eq!(next, 1 << BITS, "all keys covered");
    }

    #[test]
    fn subnet_basics() {
        let subnet = KeySubnet::new(id("1011"), 3);
        assert_eq!(subnet.prefix(), &id("101"));
        assert!(subnet.contains(&id("1010")));
        assert!(subnet.contains(&id("1011111")));
        assert!(!subnet.contains(&id("100")));
        assert_eq!(subnet.child(true), KeySubnet::new(id("1011"), 4));
        assert_eq!(subnet.child(false), KeySubnet::new(id("1010"), 4));
        assert!(subnet.covers(&subnet.child(true)));
        assert!(!subnet.child(true).covers(&subnet));
        assert_eq!(
            u128::from(subnet.last()) - u128::from(subnet.first()) + 1,
            subnet.size()
        );
        assert_eq!(KeySubnet::ALL.size(), 1 << BITS);
        assert!(KeySubnet::ALL.contains(&NodeId::MAX));
        assert_eq!(KeySubnet::new(NodeId::MAX, BITS).size(), 1);
    }

    #[test]
    fn owner_is_xor_closest() {
        let nodes = [id("0001"), id("0011"), id("1000"), id("1110")];
        assert_eq!(key_owner(&id("0010"), &nodes), Some(id("0011")));
        assert_eq!(key_owner(&id("0001"), &nodes), Some(id("0001")));
        assert_eq!(key_owner(&id("1100"), &nodes), Some(id("1110")));
        assert_eq!(key_owner(&id("1010"), &nodes), Some(id("1000")));
        assert_eq!(key_owner(&id("0100"), &nodes), Some(id("0001")));
        // 0001 and 0011 share one bit with 0110, the XOR metric decides by the third bit
        assert_eq!(key_owner(&id("0110"), &nodes), Some(id("0011")));
        assert_eq!(key_owner(&id("0100"), &[]), None);
    }

    #[test]
    fn isolated_node_owns_all_keys() {
        let root = id("1010");
        let routes = derive_key_routes(root, &[]);
        assert_eq!(routes, vec![(KeySubnet::ALL, KeyTarget::Local)]);
    }

    #[test]
    fn each_branch_is_routed_to_one_contact() {
        // the root knows all nodes, e.g., because they fit into its last bucket
        let root = id("00110");
        let branches = [
            // 10010, 10111, 11101
            Branch::via(id("10010")),
            // 01001, 01100, 01111
            Branch::via(id("01111")),
            // 00000, 00011
            Branch::via(id("00000")),
            // 0010 and 00111 are empty
        ];
        let mut routes = derive_key_routes(root, &branches);
        assert_partition(&routes);
        routes.sort_by_key(|(subnet, _)| *subnet);
        assert_eq!(
            routes,
            vec![
                (KeySubnet::new(id("000"), 3), KeyTarget::Via(id("00000"))),
                (KeySubnet::new(id("001"), 3), KeyTarget::Local),
                (KeySubnet::new(id("01"), 2), KeyTarget::Via(id("01111"))),
                (KeySubnet::new(id("1"), 1), KeyTarget::Via(id("10010"))),
            ]
        );
        // the key of 00011 is forwarded to 00000, which shares one more bit with it
        assert_eq!(lookup(&routes, &id("00011")), KeyTarget::Via(id("00000")));
    }

    #[test]
    fn empty_branches_mirror_the_other_half() {
        // root 1010..., branches 0 (0...) and 1 (11...) empty
        let root = id("1010");
        let branches = [
            Branch::EMPTY,
            Branch::EMPTY,
            Branch::via(id("1001")),
            Branch::via(id("1011")),
        ];
        let routes = derive_key_routes(root, &branches);
        assert_partition(&routes);
        // 3 routes of the subnet 10..., mirrored into 11... and then into 0...
        assert_eq!(routes.len(), 12, "{routes:?}");

        // 0111 is routed like 1111 and 1011
        assert_eq!(lookup(&routes, &id("0111")), KeyTarget::Via(id("1011")));
        assert_eq!(lookup(&routes, &id("0110")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("0000")), KeyTarget::Via(id("1001")));
        assert_eq!(lookup(&routes, &id("1100")), KeyTarget::Via(id("1001")));
        assert_eq!(lookup(&routes, &id("1110")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("1000")), KeyTarget::Via(id("1001")));
        assert_eq!(lookup(&routes, &id("1010")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("10101")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("1011")), KeyTarget::Via(id("1011")));
    }

    #[test]
    fn long_shared_prefix_exceeds_the_limit() {
        // only root and one node, which share all bits but the last one: their keys are only
        // distinguished by the last bit, which needs a route for every key
        let root = NodeId::ZERO;
        let mut branches = [Branch::EMPTY; BITS as usize];
        branches[BITS as usize - 1] = Branch::via(NodeId::from(1u128));
        let routes = derive_key_routes(root, &branches);
        assert_partition(&routes);
        assert!(
            routes.len() <= 2 * MAX_MIRRORED_ROUTES + BITS as usize,
            "{}",
            routes.len()
        );
        assert_eq!(lookup(&routes, &NodeId::from(2u128)), KeyTarget::Local);
        assert_eq!(
            lookup(&routes, &NodeId::from(3u128)),
            KeyTarget::Via(NodeId::from(1u128))
        );
        assert_eq!(lookup(&routes, &NodeId::MAX), KeyTarget::Unroutable);

        // foreign nodes sharing a long prefix are reached via a single route to one of them
        let root = id("1");
        let routes = derive_key_routes(root, &[Branch::via(NodeId::ZERO)]);
        assert_eq!(
            routes,
            vec![
                (KeySubnet::new(root, 1), KeyTarget::Local),
                (
                    KeySubnet::new(NodeId::ZERO, 1),
                    KeyTarget::Via(NodeId::ZERO)
                ),
            ]
        );
    }

    #[test]
    fn branches_without_reachable_contact_are_unroutable() {
        let unreachable = Branch {
            present: true,
            via: None,
        };
        let root = id("0000");
        let routes = derive_key_routes(root, &[unreachable, unreachable]);
        assert_partition(&routes);
        assert_eq!(lookup(&routes, &id("1")), KeyTarget::Unroutable);
        assert_eq!(lookup(&routes, &id("011")), KeyTarget::Unroutable);
        assert_eq!(lookup(&routes, &id("001")), KeyTarget::Local);

        // an empty branch mirrors the unroutable keys
        let routes = derive_key_routes(root, &[Branch::EMPTY, unreachable]);
        assert_partition(&routes);
        assert_eq!(lookup(&routes, &id("11")), KeyTarget::Unroutable);
        assert_eq!(lookup(&routes, &id("10")), KeyTarget::Local);
    }

    #[test]
    #[should_panic(expected = "exceed")]
    fn more_branches_than_bits_are_rejected() {
        derive_key_routes(NodeId::ZERO, &[Branch::EMPTY; BITS as usize + 1]);
    }

    /// A node's knowledge, as a converged routing table provides it:
    /// a random contact of each non-empty branch, which is unreachable with the given
    /// probability.
    fn routes_of(
        root: NodeId,
        nodes: &[NodeId],
        rng: &mut StdRng,
        unreachable: f64,
    ) -> Vec<(KeySubnet, KeyTarget)> {
        let mut members = vec![Vec::new(); BITS as usize];
        for node in nodes.iter().filter(|node| **node != root) {
            members[shared_prefix_length(&root, node) as usize].push(*node);
        }
        let branches: Vec<_> = members
            .into_iter()
            .map(|members| {
                let reachable: Vec<_> = members
                    .iter()
                    .filter(|_| !rng.random_bool(unreachable))
                    .collect();
                Branch {
                    present: !members.is_empty(),
                    via: (!reachable.is_empty())
                        .then(|| *reachable[rng.random_range(0..reachable.len())]),
                }
            })
            .collect();
        derive_key_routes(root, &branches)
    }

    fn random_nodes(rng: &mut StdRng, n: usize, clustered: bool) -> Vec<NodeId> {
        let mut nodes: Vec<_> = (0..n)
            .map(|_| {
                let mut value = rng.random::<u128>() & ID_MASK;
                if clustered && rng.random_bool(0.5) {
                    // many nodes sharing long prefixes, which exceed the limits
                    value = (value & 0xff) | 0xabcd_ef01_2345_6789_abcd_ef01_2300;
                }
                NodeId::from(value)
            })
            .collect();
        nodes.sort();
        nodes.dedup();
        nodes
    }

    /// Routes the key hop by hop from the node `from`: returns the node delivering it locally
    /// and the number of overlay hops, or [None] if it is dropped.
    fn route(
        tables: &HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>>,
        from: NodeId,
        key: &NodeId,
    ) -> Option<(NodeId, usize)> {
        let mut current = from;
        for hops in 0..=BITS as usize {
            match lookup(&tables[&current], key) {
                KeyTarget::Local => return Some((current, hops)),
                KeyTarget::Via(next) => {
                    assert!(
                        compare_owner_claims(key, &next, &current).is_lt(),
                        "{current} forwards {key} to {next}, which is not closer"
                    );
                    current = next;
                }
                KeyTarget::Unroutable => return None,
            }
        }
        panic!("routing loop for key {key}");
    }

    /// The numbers of routes of the nodes, sorted.
    fn route_counts(tables: &HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>>) -> Vec<usize> {
        let mut counts: Vec<usize> = tables.values().map(Vec::len).collect();
        counts.sort();
        counts
    }

    #[test]
    fn hop_by_hop_routing_reaches_owner() {
        let mut rng = StdRng::seed_from_u64(0x6b6972);
        for (n, clustered) in [(2, false), (20, false), (200, false), (100, true)] {
            let nodes = random_nodes(&mut rng, n, clustered);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| (*root, routes_of(*root, &nodes, &mut rng, 0.0)))
                .collect();
            for routes in tables.values() {
                assert_partition(routes);
                assert!(routes.len() <= 2 * MAX_MIRRORED_ROUTES + BITS as usize);
            }
            let counts = route_counts(&tables);
            if !clustered {
                let median = counts[counts.len() / 2];
                assert!(
                    median <= 4 * n.ilog2() as usize + 8,
                    "few routes per node (median {median}, n={n})"
                );
            }

            let mut dropped = 0;
            for _ in 0..500 {
                let key = if rng.random_bool(0.2) {
                    // keys of existing nodes and their neighborhood
                    let node = u128::from(nodes[rng.random_range(0..nodes.len())]);
                    NodeId::from(node ^ (rng.random::<u128>() & 0xf))
                } else {
                    NodeId::from(rng.random::<u128>() & ID_MASK)
                };
                let owner = key_owner(&key, &nodes).unwrap();
                let from = nodes[rng.random_range(0..nodes.len())];
                match route(&tables, from, &key) {
                    Some((at, _)) => {
                        assert_eq!(at, owner, "key {key} delivered to its owner (n={n})")
                    }
                    None => dropped += 1,
                }
            }
            if clustered {
                // nodes sharing 104 bits exceed the limits of the routes
                assert!(dropped < 250, "{dropped} keys dropped (n={n})");
            } else {
                assert_eq!(dropped, 0, "all keys delivered (n={n})");
            }
        }
    }

    /// Statistics of the routes per node and the overlay hops in large networks.
    ///
    /// Run with `cargo test --release -p kira-r2kad key_route_statistics -- --ignored --nocapture`.
    #[test]
    #[ignore = "takes long, prints statistics"]
    fn key_route_statistics() {
        let mut rng = StdRng::seed_from_u64(0x737461);
        for n in [1000, 5000, 20_000] {
            let nodes = random_nodes(&mut rng, n, false);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| (*root, routes_of(*root, &nodes, &mut rng, 0.0)))
                .collect();
            let counts = route_counts(&tables);
            let quantile = |q: f64| counts[((counts.len() - 1) as f64 * q) as usize];
            let limited = tables
                .values()
                .filter(|routes| routes.iter().any(|(_, t)| *t == KeyTarget::Unroutable))
                .count();
            let mean = counts.iter().sum::<usize>() as f64 / counts.len() as f64;
            println!(
                "n={n}: routes per node mean {mean:.1}, median {}, p90 {}, p99 {}, max {}; \
                 nodes exceeding the limit: {limited}",
                quantile(0.5),
                quantile(0.9),
                quantile(0.99),
                quantile(1.0),
            );
            let (mut dropped, mut hops, mut max_hops) = (0, 0, 0);
            let keys = 20_000;
            for _ in 0..keys {
                let key = NodeId::from(rng.random::<u128>() & ID_MASK);
                let from = nodes[rng.random_range(0..nodes.len())];
                match route(&tables, from, &key) {
                    Some((at, count)) => {
                        assert_eq!(at, key_owner(&key, &nodes).unwrap());
                        hops += count;
                        max_hops = max_hops.max(count);
                    }
                    None => dropped += 1,
                }
            }
            println!(
                "  overlay hops mean {:.2}, max {max_hops}; random keys dropped: {dropped} of \
                 {keys}",
                hops as f64 / (keys - dropped) as f64
            );
        }
    }

    #[test]
    fn unreachable_contacts_cause_no_loops_or_misdelivery() {
        let mut rng = StdRng::seed_from_u64(0x756e72);
        for (n, clustered) in [(100, false), (200, false), (100, true)] {
            let nodes = random_nodes(&mut rng, n, clustered);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| (*root, routes_of(*root, &nodes, &mut rng, 0.2)))
                .collect();
            let (mut delivered, mut dropped) = (0, 0);
            for _ in 0..500 {
                let key = NodeId::from(rng.random::<u128>() & ID_MASK);
                let owner = key_owner(&key, &nodes).unwrap();
                let from = nodes[rng.random_range(0..nodes.len())];
                match route(&tables, from, &key) {
                    Some((at, _)) => {
                        assert_eq!(at, owner, "key {key} misdelivered");
                        delivered += 1;
                    }
                    None => dropped += 1,
                }
            }
            assert!(delivered > dropped, "most keys are still delivered");
        }
    }
}
