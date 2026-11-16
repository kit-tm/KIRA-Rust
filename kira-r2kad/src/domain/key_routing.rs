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
//! With `L` being the index of its last bucket:
//!
//! - For each non-empty bucket `i < L` the subnet of the bucket is routed to a contact in it:
//!   every node in it is closer to the keys of the subnet than the node itself.
//! - The subnet of the last bucket, of which the node knows all nodes, is split exactly by the
//!   owners of the keys. Keys owned by the node itself are delivered locally.
//! - Where one half of a subnet contains no node, the XOR-closest node of its keys only depends
//!   on the bits after the one distinguishing the halves: the routes of the other half are
//!   *mirrored* into the empty half. This applies to empty buckets `i < L` and to empty parts of
//!   the last bucket's subnet.
//!
//! Every hop strictly decreases the XOR distance to the key, so the packet reaches the owner.
//!
//! ## Limits
//!
//! Mirroring doubles the routes per empty level above a split of the nodes, e.g., two nodes
//! sharing a long prefix beyond all others need routes for every combination of the bits in
//! between. Subnets of foreign nodes are therefore routed to a single node in them
//! (which is closer to the keys) if their split needs more than [MAX_FOREIGN_SPLIT] routes,
//! and a node doesn't mirror more than [MAX_MIRRORED_ROUTES] routes of its own subnet:
//! packets to the remaining keys are dropped ([KeyTarget::Unroutable]). With random
//! [NodeId]s this is rare (probability about 2<sup>-11</sup> per node).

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
        KeySubnet::new(*root, index).child(!bit(u128::from(*root), index))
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

/// Maximum number of routes of the node's own part of the key space that are mirrored into an
/// empty half (see [Limits](self#limits)).
pub const MAX_MIRRORED_ROUTES: usize = 4096;

/// Maximum number of routes splitting a subnet of foreign nodes exactly by the owners of its
/// keys; otherwise it is routed to a single node in it (see [Limits](self#limits)).
pub const MAX_FOREIGN_SPLIT: usize = 16;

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

    let far_members = far
        .iter()
        .enumerate()
        .filter(|(_, bucket)| bucket.present)
        .map(|(index, bucket)| Member {
            subnet: bucket_subnet(&root, index as u8, last),
            via: bucket.via,
            is_root: false,
        });
    let close_members = close
        .iter()
        .filter(|node| {
            debug_assert!(
                own_subnet.contains(&node.id),
                "close node {} outside of {own_subnet}",
                node.id
            );
            node.id != root && own_subnet.contains(&node.id)
        })
        .map(|node| Member {
            subnet: KeySubnet::new(node.id, BITS),
            via: node.reachable.then_some(node.id),
            is_root: false,
        });
    let mut members: Vec<Member> = far_members
        .chain(close_members)
        .chain(std::iter::once(Member {
            subnet: KeySubnet::new(root, BITS),
            via: None,
            is_root: true,
        }))
        .collect();
    members.sort_by_key(|member| member.subnet);
    members.dedup_by_key(|member| member.subnet);

    let derivation = Derivation { root, members };
    let mut owners = Vec::with_capacity(far.len() + 2 * derivation.members.len());
    let indices: Vec<usize> = (0..derivation.members.len()).collect();
    derivation.split(KeySubnet::ALL, &indices, &mut owners);

    owners
        .into_iter()
        .map(|(subnet, owner)| (subnet, derivation.target(owner, &subnet)))
        .collect()
}

/// A part of the key space known to the root: a non-empty far bucket or a single node.
#[derive(Debug, Clone, Copy)]
struct Member {
    /// The [NodeId]s of the member.
    subnet: KeySubnet,
    /// The reachable node packets to the member are forwarded to.
    via: Option<NodeId>,
    /// Whether the member is the root.
    is_root: bool,
}

/// Who receives the packets to the keys of a subnet.
#[derive(Debug, Clone, Copy)]
enum Owner {
    /// The member, which owns the keys or contains their owner.
    Member(usize),
    /// Any reachable node closer to the keys than the root.
    Closer,
    /// Nobody.
    Unroutable,
}

struct Derivation {
    root: NodeId,
    /// Disjoint and sorted.
    members: Vec<Member>,
}

impl Derivation {
    /// Splits the `subnet` by the owners of its keys among the `group` of members, which are all
    /// in the subnet and sorted.
    fn split(&self, subnet: KeySubnet, group: &[usize], out: &mut Vec<(KeySubnet, Owner)>) {
        if let [single] = group {
            out.push((subnet, Owner::Member(*single)));
            return;
        }
        // distinct members within the subnet differ in a later bit
        let depth = subnet.length();
        let ones = group.partition_point(|index| {
            !bit(u128::from(*self.members[*index].subnet.prefix()), depth)
        });
        let (lower, upper) = group.split_at(ones);
        if !lower.is_empty() && !upper.is_empty() {
            self.split(subnet.child(false), lower, out);
            self.split(subnet.child(true), upper, out);
            return;
        }

        // one half is empty: the XOR-closest member of its keys is the one of the keys with the
        // bit at `depth` inverted, as all members have the same bit there
        let (occupied, one) = if lower.is_empty() {
            (upper, true)
        } else {
            (lower, false)
        };
        let with_root = occupied.iter().any(|index| self.members[*index].is_root);
        let mut inner = Vec::new();
        self.split(subnet.child(one), occupied, &mut inner);
        let limit = if with_root {
            MAX_MIRRORED_ROUTES
        } else {
            MAX_FOREIGN_SPLIT
        };
        if let [(_, owner)] = inner[..] {
            // both halves have the same owner
            out.push((subnet, owner));
        } else if inner.len() <= limit {
            let mirrored: Vec<_> = inner
                .iter()
                .map(|(subnet, owner)| (subnet.mirrored(depth), *owner))
                .collect();
            out.extend(inner);
            out.extend(mirrored);
        } else if with_root {
            out.extend(inner);
            out.push((subnet.child(!one), Owner::Unroutable));
        } else {
            // every node in the subnet is closer to its keys than the root outside of it
            out.push((subnet, Owner::Closer));
        }
    }

    /// The target of the keys of the `subnet` received by the `owner`.
    fn target(&self, owner: Owner, subnet: &KeySubnet) -> KeyTarget {
        match owner {
            Owner::Member(index) => {
                let member = &self.members[index];
                if member.is_root {
                    KeyTarget::Local
                } else {
                    member
                        .via
                        .map_or_else(|| self.closer(subnet), KeyTarget::Via)
                }
            }
            Owner::Closer => self.closer(subnet),
            Owner::Unroutable => KeyTarget::Unroutable,
        }
    }

    /// The reachable node closest to the keys of the `subnet` among those closer to all of them
    /// than the root.
    ///
    /// Packets of an unreachable owner are forwarded to it: as every hop decreases the distance,
    /// the packets reach the owner or are dropped, but never loop or are delivered to another
    /// node.
    fn closer(&self, subnet: &KeySubnet) -> KeyTarget {
        let prefix = u128::from(*subnet.prefix());
        self.members
            .iter()
            .filter_map(|member| member.via)
            .filter(|node| {
                // the first bit distinguishing the node from the root decides for all keys
                // if it is part of the prefix
                let depth = shared_prefix_length(node, &self.root);
                depth < subnet.length() && bit(u128::from(*node), depth) == bit(prefix, depth)
            })
            .min_by_key(|node| u128::from(*node) ^ prefix)
            .map_or(KeyTarget::Unroutable, KeyTarget::Via)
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
        let routes = derive_key_routes(root, &[], &[]);
        assert_eq!(routes, vec![(KeySubnet::ALL, KeyTarget::Local)]);
    }

    #[test]
    fn empty_buckets_mirror_the_other_half() {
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
        let close = [CloseNode {
            id: NodeId::from(1u128),
            reachable: true,
        }];
        let routes = derive_key_routes(root, &[], &close);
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

        // foreign nodes sharing a long prefix are reached via a single route to one of them,
        // which is closer to all keys of their subnet
        let root = id("1");
        let close = [NodeId::ZERO, NodeId::from(1u128)].map(|id| CloseNode {
            id,
            reachable: true,
        });
        let routes = derive_key_routes(root, &[], &close);
        assert_eq!(
            routes,
            vec![
                (
                    KeySubnet::new(NodeId::ZERO, 1),
                    KeyTarget::Via(NodeId::ZERO)
                ),
                (KeySubnet::new(root, 1), KeyTarget::Local),
            ]
        );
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
        // 0100 is closer to the keys 01... than the root
        assert_eq!(lookup(&routes, &id("0111")), KeyTarget::Via(id("0100")));
        // also to the keys 11..., which are routed like 01...
        assert_eq!(lookup(&routes, &id("1111")), KeyTarget::Via(id("0100")));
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

    /// Routes the key hop by hop from the node `from`:
    /// returns the node delivering it locally, or [None] if it is dropped.
    fn route(
        tables: &HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>>,
        from: NodeId,
        key: &NodeId,
    ) -> Option<NodeId> {
        let mut current = from;
        for _ in 0..=2 * BITS as usize {
            match lookup(&tables[&current], key) {
                KeyTarget::Local => return Some(current),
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

    /// Quantiles of the number of routes per node.
    fn route_counts(tables: &HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>>) -> Vec<usize> {
        let mut counts: Vec<usize> = tables.values().map(Vec::len).collect();
        counts.sort();
        counts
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
            for routes in tables.values() {
                assert_partition(routes);
                assert!(routes.len() <= 2 * MAX_MIRRORED_ROUTES + 2 * BITS as usize);
            }
            let counts = route_counts(&tables);
            if !clustered {
                let median = counts[counts.len() / 2];
                assert!(
                    median <= BITS as usize / 2 + 4 * k,
                    "few routes per node (median {median}, n={n}, k={k})"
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
                    Some(at) => {
                        assert_eq!(at, owner, "key {key} delivered to its owner (n={n}, k={k})")
                    }
                    None => dropped += 1,
                }
            }
            if clustered {
                // nodes sharing 104 bits exceed the limits of the routes
                assert!(dropped < 250, "{dropped} keys dropped (n={n}, k={k})");
            } else {
                assert_eq!(dropped, 0, "all keys delivered (n={n}, k={k})");
            }
        }
    }

    /// Statistics of the routes per node in large networks.
    ///
    /// Run with `cargo test --release -p kira-r2kad key_route_statistics -- --ignored --nocapture`.
    #[test]
    #[ignore = "takes long, prints statistics"]
    fn key_route_statistics() {
        let mut rng = StdRng::seed_from_u64(0x737461);
        for (n, k) in [(1000, 3), (1000, 20), (5000, 20)] {
            let nodes = random_nodes(&mut rng, n, false);
            let tables: HashMap<NodeId, Vec<(KeySubnet, KeyTarget)>> = nodes
                .iter()
                .map(|root| (*root, ideal_routes(*root, &nodes, k, &mut rng)))
                .collect();
            let counts = route_counts(&tables);
            let quantile = |q: f64| counts[((counts.len() - 1) as f64 * q) as usize];
            let limited = tables
                .values()
                .filter(|routes| routes.iter().any(|(_, t)| *t == KeyTarget::Unroutable))
                .count();
            let mean = counts.iter().sum::<usize>() as f64 / counts.len() as f64;
            println!(
                "n={n} k={k}: routes per node mean {mean:.1}, median {}, p90 {}, p99 {}, max {}; \
                 nodes exceeding the limit: {limited}",
                quantile(0.5),
                quantile(0.9),
                quantile(0.99),
                quantile(1.0),
            );
            let mut dropped = 0;
            for _ in 0..20_000 {
                let key = NodeId::from(rng.random::<u128>() & ID_MASK);
                let from = nodes[rng.random_range(0..nodes.len())];
                match route(&tables, from, &key) {
                    Some(at) => assert_eq!(at, key_owner(&key, &nodes).unwrap()),
                    None => dropped += 1,
                }
            }
            println!("  random keys dropped: {dropped} of 20000");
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
                let from = nodes[rng.random_range(0..nodes.len())];
                match route(&tables, from, &key) {
                    Some(at) => {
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
