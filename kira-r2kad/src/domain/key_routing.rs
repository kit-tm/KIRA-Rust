//! Key-based routing (KBR) in the data plane.
//!
//! Besides *exact* routing to NodeIPs, KIRA routes packets to *KeyIPs*
//! (see [IpPrefixes](crate::domain::IpPrefixes)): a key is an arbitrary 112-bit identifier and a
//! packet to a KeyIP is delivered to the node that [owns](key_owner) the key.
//!
//! # Owner of a key
//!
//! The owner of a key is the node whose [NodeId] shares the longest prefix with the key.
//! If several nodes share the longest prefix, the one with the lowest [NodeId] owns the key.
//!
//! This differs from the XOR metric of the overlay only in how ties are broken.
//! It is used because the set of keys owned by a node can then be expressed with few
//! prefix routes, so that the forwarding tier can use longest prefix matching: an XOR
//! partition of the key space may need exponentially many prefixes for nodes whose
//! [NodeId]s share long prefixes.
//!
//! # Derived routes
//!
//! Every node derives a partition of the key space into [KeySubnet]s from its routing table
//! ([derive_key_routes]). With `L` being the index of its last bucket:
//!
//! - For each bucket `i < L` the subnet of the bucket is routed to a contact in it,
//!   as every contact in it shares a longer prefix with the keys of the subnet.
//! - The keys of an empty bucket `i < L` are owned by the lowest node sharing the first `i+1`
//!   bits with the node, so they are routed towards it.
//! - The subnet of the last bucket, of which the node knows all nodes, is split exactly by the
//!   owner of the keys. Keys owned by the node itself are delivered locally.
//!
//! Every hop strictly progresses towards the owner, so the packet eventually reaches it.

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
        KeySubnet::new(*root, index).child(!bit(u128::from(*root), index))
    }
}

/// Compares the nodes `a` and `b` by their claim to own the `key`:
/// the node sharing the longer prefix with the key is less, ties are broken by the lower id.
pub fn compare_owner_claims(key: &NodeId, a: &NodeId, b: &NodeId) -> Ordering {
    shared_prefix_length(b, key)
        .cmp(&shared_prefix_length(a, key))
        .then_with(|| a.cmp(b))
}

/// Returns the owner of the `key` among the given nodes:
/// the node sharing the longest prefix with the key and
/// the one with the lowest [NodeId] if several do.
///
/// Returns [None] if no node is given.
pub fn key_owner<'a>(key: &NodeId, nodes: impl IntoIterator<Item = &'a NodeId>) -> Option<NodeId> {
    nodes
        .into_iter()
        .min_by(|a, b| compare_owner_claims(key, a, b))
        .copied()
}

/// Where packets to the keys of a [KeySubnet] are sent.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum KeyTarget {
    /// The node owns the keys and delivers the packets locally.
    #[display("local")]
    Local,
    /// The packets are forwarded to the contact, which is closer to the owner.
    #[display("via {_0}")]
    Via(NodeId),
    /// The packets should be forwarded towards contacts which are currently unreachable.
    #[display("unroutable")]
    Unroutable,
}

/// What a node knows about a bucket `i` that is not its last bucket,
/// i.e., about the nodes sharing exactly `i` bits with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FarBucket {
    /// Whether any node of the bucket is known.
    pub present: bool,
    /// The contact of the bucket packets are forwarded to,
    /// [None] if none of them is reachable.
    pub via: Option<NodeId>,
}

impl FarBucket {
    /// A bucket without any known node.
    pub const EMPTY: FarBucket = FarBucket {
        present: false,
        via: None,
    };

    /// A bucket whose packets are forwarded via the contact.
    pub fn via(contact: NodeId) -> Self {
        Self {
            present: true,
            via: Some(contact),
        }
    }
}

/// A node in the subnet of the last bucket, i.e., sharing at least `L` bits with the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseNode {
    /// The [NodeId] of the node.
    pub id: NodeId,
    /// Whether packets can be forwarded to the node.
    pub reachable: bool,
}

/// Derives the partition of the key space into [KeySubnet]s and their [KeyTarget]s
/// for the node `root`.
///
/// - `far` describes the buckets `0..L` of the node, where `L` is the index of its last bucket.
/// - `close` are the nodes sharing at least `L` bits with the root, except the root itself.
///   The root has to know all of them.
///
/// The returned subnets don't overlap and cover all keys.
pub fn derive_key_routes(
    root: NodeId,
    far: &[FarBucket],
    close: &[CloseNode],
) -> Vec<(KeySubnet, KeyTarget)> {
    let last = u8::try_from(far.len())
        .ok()
        .filter(|last| *last < BITS)
        .expect("there are less buckets than bits of a NodeId");
    let own_subnet = KeySubnet::new(root, last);

    let mut members: Vec<CloseNode> = close
        .iter()
        .filter(|node| {
            debug_assert!(
                own_subnet.contains(&node.id),
                "close node {} outside of {own_subnet}",
                node.id
            );
            node.id != root && own_subnet.contains(&node.id)
        })
        .copied()
        .chain(std::iter::once(CloseNode {
            id: root,
            reachable: true,
        }))
        .collect();
    members.sort_by_key(|node| node.id);
    members.dedup_by_key(|node| node.id);

    // Target of the keys of the subnet owned by the node.
    //
    // Keys of an unreachable owner are forwarded to the reachable node with the best claim to
    // own them, if it is better than the root's: as every hop improves the claim, the packets
    // reach the owner or are dropped, but never loop or are delivered to another node.
    let target_of = |node: &CloseNode, subnet: &KeySubnet| {
        if node.id == root {
            KeyTarget::Local
        } else if node.reachable {
            KeyTarget::Via(node.id)
        } else {
            // only the owner of the subnet may be in it, so the claims of the others are
            // the same for all keys of the subnet
            let key = subnet.prefix();
            members
                .iter()
                .filter(|other| other.reachable && other.id != root && !subnet.contains(&other.id))
                .map(|other| other.id)
                .min_by(|a, b| compare_owner_claims(key, a, b))
                .filter(|best| compare_owner_claims(key, best, &root).is_lt())
                .map_or(KeyTarget::Unroutable, KeyTarget::Via)
        }
    };

    // Target of the lowest node sharing the first `depth` bits with the root, which owns
    // the keys of the subnet.
    let lowest_from = |depth: u8, subnet: &KeySubnet| -> KeyTarget {
        for depth in depth..last {
            // the lower half of the remaining subnet is the bucket if the root's bit is set
            if bit(u128::from(root), depth) && far[depth as usize].present {
                return far[depth as usize]
                    .via
                    .map_or(KeyTarget::Unroutable, KeyTarget::Via);
            }
        }
        target_of(&members[0], subnet)
    };

    let mut routes = Vec::with_capacity(far.len() + 2 * members.len());
    for (depth, bucket) in far.iter().enumerate() {
        let depth = depth as u8;
        let subnet = bucket_subnet(&root, depth, last);
        let target = if bucket.present {
            bucket.via.map_or(KeyTarget::Unroutable, KeyTarget::Via)
        } else {
            lowest_from(depth + 1, &subnet)
        };
        routes.push((subnet, target));
    }
    split_by_owner(own_subnet, &members, &target_of, &mut routes);

    routes
}

/// Splits the `subnet` by the owners of its keys among the `members` (sorted, all in the subnet).
fn split_by_owner(
    subnet: KeySubnet,
    members: &[CloseNode],
    target_of: &impl Fn(&CloseNode, &KeySubnet) -> KeyTarget,
    routes: &mut Vec<(KeySubnet, KeyTarget)>,
) {
    if let [single] = members {
        routes.push((subnet, target_of(single, &subnet)));
        return;
    }
    // distinct members within the subnet differ in a later bit
    let depth = subnet.length();
    let ones = members.partition_point(|node| !bit(u128::from(node.id), depth));
    let (lower, upper) = members.split_at(ones);
    match (lower.is_empty(), upper.is_empty()) {
        (false, false) => {
            split_by_owner(subnet.child(false), lower, target_of, routes);
            split_by_owner(subnet.child(true), upper, target_of, routes);
        }
        // keys of an empty half are owned by the lowest node of the other half
        (true, false) => {
            let empty = subnet.child(false);
            routes.push((empty, target_of(&upper[0], &empty)));
            split_by_owner(subnet.child(true), upper, target_of, routes);
        }
        (false, true) => {
            let empty = subnet.child(true);
            routes.push((empty, target_of(&lower[0], &empty)));
            split_by_owner(subnet.child(false), lower, target_of, routes);
        }
        (true, true) => unreachable!("members are not empty"),
    }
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
    fn owner_shares_longest_prefix_then_lowest_id() {
        let nodes = [id("0001"), id("0011"), id("1000"), id("1110")];
        assert_eq!(key_owner(&id("0010"), &nodes), Some(id("0011")));
        assert_eq!(key_owner(&id("0001"), &nodes), Some(id("0001")));
        // 1100 shares 2 bits with 1110 only
        assert_eq!(key_owner(&id("1100"), &nodes), Some(id("1110")));
        // 1010 shares 1 bit with 1000 and 1110: the lower one owns it
        assert_eq!(key_owner(&id("1010"), &nodes), Some(id("1000")));
        assert_eq!(key_owner(&id("0100"), &nodes), Some(id("0001")));
        assert_eq!(key_owner(&id("0100"), &[]), None);
    }

    #[test]
    fn isolated_node_owns_all_keys() {
        let root = id("1010");
        let routes = derive_key_routes(root, &[], &[]);
        assert_eq!(routes, vec![(KeySubnet::ALL, KeyTarget::Local)]);
    }

    #[test]
    fn empty_bucket_is_routed_to_lowest_node_of_other_half() {
        // root 1010..., buckets 0 (0...) and 1 (11...) empty, bucket 2 (100...) known
        let root = id("1010");
        let far = [
            FarBucket::EMPTY,
            FarBucket::EMPTY,
            FarBucket::via(id("1001")),
        ];
        let close = [CloseNode {
            id: id("1011"),
            reachable: true,
        }];
        let routes = derive_key_routes(root, &far, &close);
        assert_partition(&routes);

        // all nodes share the first bit 1, the lowest of them is in bucket 2
        assert_eq!(lookup(&routes, &id("0111")), KeyTarget::Via(id("1001")));
        // keys 11... are owned by the lowest node of 10..., also in bucket 2
        assert_eq!(lookup(&routes, &id("1100")), KeyTarget::Via(id("1001")));
        assert_eq!(lookup(&routes, &id("1000")), KeyTarget::Via(id("1001")));
        assert_eq!(lookup(&routes, &id("1010")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("10101")), KeyTarget::Local);
        assert_eq!(lookup(&routes, &id("1011")), KeyTarget::Via(id("1011")));
    }

    #[test]
    fn keys_of_unreachable_owner_go_via_better_claims() {
        // root 0000, reachable 0100, unreachable owner 0110 of the keys 011...
        let root = id("0000");
        let close = [
            CloseNode {
                id: id("0100"),
                reachable: true,
            },
            CloseNode {
                id: id("0110"),
                reachable: false,
            },
        ];
        let routes = derive_key_routes(root, &[], &close);
        assert_partition(&routes);
        // 0100 shares more bits with the keys than the root
        assert_eq!(lookup(&routes, &id("0111")), KeyTarget::Via(id("0100")));
        // the root shares as many bits with keys 0001 as 0100 does
        assert_eq!(lookup(&routes, &id("0001")), KeyTarget::Local);

        // with only the root left, the keys are dropped instead of delivered locally
        let routes = derive_key_routes(root, &[], &close[1..]);
        assert_eq!(lookup(&routes, &id("0111")), KeyTarget::Unroutable);
    }

    #[test]
    fn unreachable_nodes_are_unroutable() {
        let root = id("0000");
        let far = [FarBucket {
            present: true,
            via: None,
        }];
        let close = [CloseNode {
            id: id("01"),
            reachable: false,
        }];
        let routes = derive_key_routes(root, &far, &close);
        assert_partition(&routes);
        assert_eq!(lookup(&routes, &id("1")), KeyTarget::Unroutable);
        assert_eq!(lookup(&routes, &id("011")), KeyTarget::Unroutable);
        assert_eq!(lookup(&routes, &id("001")), KeyTarget::Local);
    }

    /// A node's knowledge, as a converged routing table with bucket size `k` would provide it.
    fn ideal_routes(
        root: NodeId,
        nodes: &[NodeId],
        k: usize,
        rng: &mut StdRng,
    ) -> Vec<(KeySubnet, KeyTarget)> {
        routes_with_unreachable(root, nodes, k, rng, 0.0)
    }

    /// Like [ideal_routes], but each contact is unreachable with the given probability.
    fn routes_with_unreachable(
        root: NodeId,
        nodes: &[NodeId],
        k: usize,
        rng: &mut StdRng,
        unreachable: f64,
    ) -> Vec<(KeySubnet, KeyTarget)> {
        let others: Vec<_> = nodes.iter().filter(|n| **n != root).copied().collect();
        // the last bucket holds at most k nodes
        let last = (0..BITS)
            .find(|l| {
                others
                    .iter()
                    .filter(|n| shared_prefix_length(&root, n) >= *l)
                    .count()
                    <= k
            })
            .unwrap();
        let far: Vec<_> = (0..last)
            .map(|depth| {
                let bucket: Vec<_> = others
                    .iter()
                    .filter(|n| shared_prefix_length(&root, n) == depth)
                    .collect();
                if bucket.is_empty() {
                    FarBucket::EMPTY
                } else if rng.random_bool(unreachable) {
                    FarBucket {
                        present: true,
                        via: None,
                    }
                } else {
                    FarBucket::via(*bucket[rng.random_range(0..bucket.len())])
                }
            })
            .collect();
        let close: Vec<_> = others
            .iter()
            .filter(|n| shared_prefix_length(&root, n) >= last)
            .map(|id| CloseNode {
                id: *id,
                reachable: !rng.random_bool(unreachable),
            })
            .collect();
        derive_key_routes(root, &far, &close)
    }

    fn random_nodes(rng: &mut StdRng, n: usize, clustered: bool) -> Vec<NodeId> {
        let mut nodes: Vec<_> = (0..n)
            .map(|_| {
                let mut value = rng.random::<u128>() & ID_MASK;
                if clustered && rng.random_bool(0.5) {
                    // many nodes sharing long prefixes, which an XOR partition can't handle
                    value = (value & 0xff) | 0xabcd_ef01_2345_6789_abcd_ef01_2300;
                }
                NodeId::from(value)
            })
            .collect();
        nodes.sort();
        nodes.dedup();
        nodes
    }

    #[test]
    fn hop_by_hop_routing_reaches_owner() {
        let mut rng = StdRng::seed_from_u64(0x6b6972);
        for (n, k, clustered) in [
            (2, 3, false),
            (20, 3, false),
            (200, 3, false),
            (200, 20, false),
            (100, 3, true),
            (100, 20, true),
        ] {
            let nodes = random_nodes(&mut rng, n, clustered);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| (*root, ideal_routes(*root, &nodes, k, &mut rng)))
                .collect();
            let mut max_entries = 0;
            for routes in tables.values() {
                assert_partition(routes);
                max_entries = max_entries.max(routes.len());
            }
            assert!(
                max_entries <= BITS as usize + 2 * (k + 1),
                "few routes ({max_entries}) per node"
            );

            for _ in 0..500 {
                let key = if rng.random_bool(0.2) {
                    // keys of existing nodes and their neighborhood
                    let node = u128::from(nodes[rng.random_range(0..nodes.len())]);
                    NodeId::from(node ^ (rng.random::<u128>() & 0xf))
                } else {
                    NodeId::from(rng.random::<u128>() & ID_MASK)
                };
                let owner = key_owner(&key, &nodes).unwrap();
                let mut current = nodes[rng.random_range(0..nodes.len())];
                let mut hops = 0;
                loop {
                    match lookup(&tables[&current], &key) {
                        KeyTarget::Local => break,
                        KeyTarget::Via(next) => current = next,
                        KeyTarget::Unroutable => panic!("all nodes are reachable"),
                    }
                    hops += 1;
                    assert!(hops <= 2 * BITS as usize, "routing loop for key {key}");
                }
                assert_eq!(
                    current, owner,
                    "key {key} delivered to its owner (n={n}, k={k})"
                );
            }
        }
    }

    #[test]
    fn unreachable_contacts_cause_no_loops_or_misdelivery() {
        let mut rng = StdRng::seed_from_u64(0x756e72);
        for (n, k, clustered) in [(100, 3, false), (200, 20, false), (100, 3, true)] {
            let nodes = random_nodes(&mut rng, n, clustered);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| {
                    let routes = routes_with_unreachable(*root, &nodes, k, &mut rng, 0.2);
                    (*root, routes)
                })
                .collect();
            let (mut delivered, mut dropped) = (0, 0);
            for _ in 0..500 {
                let key = NodeId::from(rng.random::<u128>() & ID_MASK);
                let owner = key_owner(&key, &nodes).unwrap();
                let mut current = nodes[rng.random_range(0..nodes.len())];
                let mut hops = 0;
                loop {
                    match lookup(&tables[&current], &key) {
                        KeyTarget::Local => {
                            assert_eq!(current, owner, "key {key} misdelivered");
                            delivered += 1;
                            break;
                        }
                        KeyTarget::Via(next) => current = next,
                        KeyTarget::Unroutable => {
                            dropped += 1;
                            break;
                        }
                    }
                    hops += 1;
                    assert!(hops <= 2 * BITS as usize, "routing loop for key {key}");
                }
            }
            assert!(delivered > dropped, "most keys are still delivered");
        }
    }
}
