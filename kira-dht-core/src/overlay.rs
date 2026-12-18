//! This node's view of the overlay: The valid contacts of kirad.
//!
//! Mirrors the routing table of kirad from its contact notifications.
//! The questions of the DHT - closest nodes, next hop, root and authority -
//! are answered locally without a call to kirad per message.
//!
//! [Node], [Contact] and [ContactEvent] hold what the DHT needs of kirad's notifications;
//! the driver converts those of kirad's northbound interface.

use std::{
    collections::BTreeMap,
    net::Ipv6Addr,
};

use kira_r2kad::domain::{
    Ipv6Prefix16,
    NodeId,
};

/// This node as reported by kirad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// NodeID of this node.
    pub id: NodeId,
    /// IPv6 address of this node.
    pub address: Ipv6Addr,
    /// Prefix of the KeyIPs if the fast forwarding tier of this node routes them
    /// (key-based routing); [`None`] otherwise.
    pub key_ip_prefix: Option<Ipv6Prefix16>,
}

impl Node {
    /// The KeyIP of `key`, routed to the node closest to it, if this node supports
    /// key-based routing.
    pub fn key_ip(&self, key: &NodeId) -> Option<Ipv6Addr> {
        const KEY_BITS: u32 = Ipv6Addr::BITS - Ipv6Prefix16::LENGTH as u32;
        self.key_ip_prefix.map(|prefix| {
            Ipv6Addr::from_bits((u128::from(prefix.bits()) << KEY_BITS) | u128::from(*key))
        })
    }
}

/// An overlay contact of the routing table of kirad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    /// NodeID of the contact.
    pub id: NodeId,
    /// IPv6 address of the contact, reachable via the fast-forwarding tier.
    pub address: Ipv6Addr,
    /// Whether the contact is currently valid (reachable).
    pub valid: bool,
}

/// A contact notification of kirad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactEvent {
    /// The contact became valid, or is valid (initial events).
    Valid(Contact),
    /// The contact became invalid.
    Invalid(Contact),
    /// The contact was removed from the routing table.
    Removed(Contact),
    /// The contact `old` was replaced by `new`.
    Replaced {
        /// The replaced contact.
        old: Contact,
        /// The new contact.
        new: Contact,
    },
}

/// XOR distance of `id` to `key`.
pub fn distance(id: &NodeId, key: &NodeId) -> u128 {
    u128::from(*id ^ *key)
}

/// The view of the overlay of this node: itself and its valid contacts
/// (docs/dht-proto.md, Section 5.3).
///
/// Without a connection to kirad the view is empty: this node is root of every key.
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    /// [`None`] while not connected to kirad.
    local: Option<Node>,
    contacts: BTreeMap<NodeId, Contact>,
}

impl Overlay {
    /// The view of `local` without contacts.
    pub fn new(local: Node) -> Self {
        Self {
            local: Some(local),
            contacts: BTreeMap::new(),
        }
    }

    /// The empty view of a node not connected to kirad.
    pub fn disconnected() -> Self {
        Self::default()
    }

    /// This node; [`None`] while not connected to kirad.
    pub fn local(&self) -> Option<&Node> {
        self.local.as_ref()
    }

    /// Applies a contact notification
    ///
    /// Returns the contact if it became valid.
    pub fn apply(&mut self, event: ContactEvent) -> Option<&Contact> {
        let added = match event {
            ContactEvent::Valid(contact) => Some(contact),
            ContactEvent::Invalid(contact) | ContactEvent::Removed(contact) => {
                self.contacts.remove(&contact.id);
                None
            }
            ContactEvent::Replaced { old, new } => {
                self.contacts.remove(&old.id);
                new.valid.then_some(new)
            }
        };
        let local = self.local.as_ref()?;
        let contact = added.filter(|contact| contact.id != local.id)?;
        let id = contact.id;
        let new = self.contacts.insert(id, contact).is_none();
        new.then(|| &self.contacts[&id])
    }

    /// Whether `id` is a valid contact.
    pub fn contains(&self, id: &NodeId) -> bool {
        self.contacts.contains_key(id)
    }

    /// Up to `n` valid contacts strictly ordered by XOR distance to `key`.
    pub fn closest(&self, key: &NodeId, n: usize) -> Vec<&Contact> {
        let mut contacts: Vec<&Contact> = self.contacts.values().collect();
        contacts.sort_unstable_by_key(|contact| distance(&contact.id, key));
        contacts.truncate(n);
        contacts
    }

    /// Number of valid contacts closer to `key` than `id`.
    pub fn closer_than(&self, key: &NodeId, id: &NodeId) -> usize {
        let limit = distance(id, key);
        self.contacts
            .values()
            .filter(|contact| distance(&contact.id, key) < limit)
            .count()
    }

    /// The next overlay hop towards `key`.
    ///
    /// [`None`] if the local node is root node.
    pub fn next_hop(&self, key: &NodeId) -> Option<&Contact> {
        let local = distance(&self.local.as_ref()?.id, key);
        self.contacts
            .values()
            .filter(|contact| distance(&contact.id, key) < local)
            .min_by_key(|contact| distance(&contact.id, key))
    }

    /// Whether no valid contact are closer to `key`.
    pub fn is_root(&self, key: &NodeId) -> bool {
        self.next_hop(key).is_none()
    }

    /// Whether `sender` is authoritative for `key` from this node's view.
    ///
    /// Neither this node nor any valid contact is closer to `key` than `sender`.
    pub fn is_authoritative(&self, key: &NodeId, sender: &NodeId) -> bool {
        let limit = distance(sender, key);
        self.local
            .as_ref()
            .is_some_and(|local| distance(&local.id, key) > limit)
            && self.closer_than(key, sender) == 0
    }

    /// Whether this node is a replica of `key`.
    ///
    /// The closest node to `key` is this node or one of its `k` closest contacts:
    /// ```text
    /// closest(key, 1).get(0, default=local) ∈ closest(local, k) ∪ { local }
    /// ```
    ///
    /// The root is always a replica.
    pub fn is_replica(&self, key: &NodeId, k: usize) -> bool {
        match self.next_hop(key) {
            None => true,
            // a next hop requires a local node
            Some(closest) => self
                .local
                .as_ref()
                .is_some_and(|local| self.closer_than(&local.id, &closest.id) < k),
        }
    }

    /// The `k` closest contacts to `key`, closest first: the nodes a replica syncs an
    /// entry at.
    ///
    /// Empty if this node isn't a replica of `key` ([Overlay::is_replica]).
    pub fn other_replicas(&self, key: &NodeId, k: usize) -> Vec<&Contact> {
        if !self.is_replica(key, k) {
            return Vec::new();
        }
        self.closest(key, k)
    }

    /// The contacts closer to `key` than this node and the `k` closest contacts to `key`,
    /// closest first: the nodes a replica forwards received elements to.
    ///
    /// Empty if this node isn't a replica of `key` ([Overlay::is_replica]).
    pub fn forward_targets(&self, key: &NodeId, k: usize) -> Vec<&Contact> {
        if !self.is_replica(key, k) {
            return Vec::new();
        }
        let Some(local) = &self.local else {
            return Vec::new();
        };
        let closer = self.closer_than(key, &local.id);
        self.closest(key, closer.max(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u128) -> Node {
        Node {
            id: NodeId::from(id),
            address: Ipv6Addr::from_bits(id),
            key_ip_prefix: None,
        }
    }

    fn contact(id: u128) -> Contact {
        Contact {
            id: NodeId::from(id),
            address: Ipv6Addr::from_bits(id),
            valid: true,
        }
    }

    fn ids(contacts: Vec<&Contact>) -> Vec<u128> {
        contacts
            .iter()
            .map(|contact| u128::from(contact.id))
            .collect()
    }

    fn overlay(local: u128, contacts: &[u128]) -> Overlay {
        let mut overlay = Overlay::new(node(local));
        for id in contacts {
            overlay.apply(ContactEvent::Valid(contact(*id)));
        }
        overlay
    }

    #[test]
    fn follows_contact_events() {
        let mut overlay = Overlay::new(node(0b1000));
        assert!(overlay.contacts.is_empty());
        assert!(overlay.apply(ContactEvent::Valid(contact(1))).is_some());
        // already known
        assert!(overlay.apply(ContactEvent::Valid(contact(1))).is_none());
        // this node itself
        assert!(
            overlay
                .apply(ContactEvent::Valid(contact(0b1000)))
                .is_none()
        );
        assert_eq!(overlay.contacts.len(), 1);

        assert!(overlay.apply(ContactEvent::Invalid(contact(1))).is_none());
        assert!(overlay.contacts.is_empty());
        overlay.apply(ContactEvent::Valid(contact(1)));
        let replaced = overlay.apply(ContactEvent::Replaced {
            old: contact(1),
            new: contact(2),
        });
        assert_eq!(replaced.map(|contact| contact.id), Some(NodeId::from(2)));
        assert!(!overlay.contacts.contains_key(&NodeId::from(1)));
        let mut invalid = contact(3);
        invalid.valid = false;
        assert!(
            overlay
                .apply(ContactEvent::Replaced {
                    old: contact(2),
                    new: invalid,
                })
                .is_none()
        );
        assert!(overlay.contacts.is_empty());
        overlay.apply(ContactEvent::Valid(contact(4)));
        overlay.apply(ContactEvent::Removed(contact(4)));
        assert!(overlay.contacts.is_empty());
    }

    #[test]
    fn closest_and_next_hop() {
        let overlay = overlay(0b1000, &[0b0001, 0b0011, 0b1100, 0b1111]);
        let key = NodeId::from(0b0010);
        assert_eq!(ids(overlay.closest(&key, 2)), vec![0b0011, 0b0001]);
        assert_eq!(ids(overlay.closest(&key, 10)).len(), 4);
        assert_eq!(
            overlay.next_hop(&key).map(|c| u128::from(c.id)),
            Some(0b0011)
        );
        assert!(!overlay.is_root(&key));

        // this node is the closest
        let key = NodeId::from(0b1001);
        assert!(overlay.is_root(&key));
        assert!(overlay.is_replica(&key, 1));
        assert_eq!(
            ids(overlay.other_replicas(&key, 3)),
            vec![0b1100, 0b1111, 0b0001]
        );
    }

    #[test]
    fn replicas_and_authority() {
        let overlay = overlay(0b1000, &[0b0001, 0b0011, 0b1100, 0b1101]);
        let key = NodeId::from(0b0000);
        // the closest node to the key is 0001; distances to the local node:
        // 1100 (0100) < 1101 (0101) < 0001 (1001) < 0011 (1011)
        assert!(!overlay.is_replica(&key, 2));
        assert!(overlay.other_replicas(&key, 2).is_empty());
        assert!(overlay.is_replica(&key, 3));
        assert_eq!(
            ids(overlay.other_replicas(&key, 3)),
            vec![0b0001, 0b0011, 0b1100]
        );

        // not decided by the number of contacts closer to the key than the local node:
        // only 0001 and 0011 are closer to 0010, but its closest node 0011 isn't among the
        // 3 closest contacts of the local node
        let key = NodeId::from(0b0010);
        assert_eq!(overlay.closer_than(&key, &NodeId::from(0b1000)), 2);
        assert_eq!(ids(overlay.closest(&key, 1)), vec![0b0011]);
        assert!(!overlay.is_replica(&key, 3));
        assert!(overlay.is_replica(&key, 4));

        // the root is a replica, even if its closest contact isn't among its k closest:
        // 1101 is the closest contact to 1001, but 1100 is closer to the local node
        let key = NodeId::from(0b1001);
        assert!(overlay.is_root(&key));
        assert_eq!(ids(overlay.closest(&key, 1)), vec![0b1101]);
        assert_eq!(ids(overlay.closest(&NodeId::from(0b1000), 1)), vec![0b1100]);
        assert!(overlay.is_replica(&key, 1));
        // without contacts, this node is the root of every key
        assert!(Overlay::new(node(0b1000)).is_replica(&key, 1));

        // the closest contact is authoritative, the others aren't
        let key = NodeId::from(0b0000);
        assert!(overlay.is_authoritative(&key, &NodeId::from(0b0001)));
        assert!(!overlay.is_authoritative(&key, &NodeId::from(0b0011)));
        // an unknown node closer than all contacts is the root as far as this node knows
        assert!(overlay.is_authoritative(&key, &NodeId::from(0b0000)));
        // a node farther than this node never is
        assert!(!overlay.is_authoritative(&key, &NodeId::from(0b1100)));
    }
}
