//! Derives the KeyTable entries for key-based routing in the data plane.
//!
//! See [key_routing](crate::domain::key_routing) for how keys are routed.

use std::{
    cmp::Ordering,
    collections::HashMap,
};

use crate::{
    domain::{
        Contact,
        KeySubnet,
        KeyTarget,
        NodeId,
        RoutingTable,
        key_routing::{
            CloseNode,
            FarBucket,
            derive_key_routes,
            shared_prefix_length,
        },
        protocol_event::forwarding::{
            KeyAction,
            KeyEntry,
            KeyTableUpdate,
            NodeIdEntry,
        },
    },
    runtime::UseCaseRuntime,
};

/// Derives the entries of the KeyTable from the routing table and the NodeId entries of the
/// contacts.
///
/// The entries partition the key space ([derive_key_routes]). Keys are forwarded exactly like
/// packets to the NodeIP of the selected contact, reusing its installed NodeId entry, so only
/// contacts are used whose path works in the forwarding tier.
///
/// It is part of [DeriveFwdTableEntries](super::derive_fwd_table_entries::DeriveFwdTableEntries),
/// which owns the NodeId entries and updates the KeyTable after every change of them.
#[derive(Debug, Default)]
pub struct KeyRoutingEntries {
    /// The entries currently installed in the forwarding tier.
    installed: HashMap<KeySubnet, KeyAction>,
    /// The derived partition of the key space, including the unroutable subnets.
    routes: Vec<(KeySubnet, KeyTarget)>,
}

impl KeyRoutingEntries {
    /// The entries currently installed in the forwarding tier.
    pub fn entries(&self) -> impl Iterator<Item = KeyEntry> + '_ {
        self.installed.iter().map(|(destination, action)| KeyEntry {
            destination: *destination,
            action: action.clone(),
        })
    }

    /// The route of packets to the key: the subnet containing it and its target.
    pub fn route_of(&self, key: &NodeId) -> Option<(KeySubnet, KeyTarget)> {
        self.routes
            .iter()
            .find(|(subnet, _)| subnet.contains(key))
            .copied()
    }

    /// Derives the partition of the key space from the routing table.
    ///
    /// Contacts without NodeId entry are unreachable.
    fn derive<'a, RT, const BUCKET_SIZE: usize>(
        root: NodeId,
        routing_table: &'a RT,
        node_entries: &HashMap<NodeId, NodeIdEntry>,
    ) -> Vec<(KeySubnet, KeyTarget)>
    where
        RT: RoutingTable<'a, BUCKET_SIZE>,
    {
        let last = routing_table.get_bucket_index(&root);
        let mut far = vec![FarBucket::EMPTY; last];
        // contact of each far bucket selected by proximity neighbor selection
        let mut selected: Vec<Option<&Contact>> = vec![None; last];
        let mut close = Vec::new();

        for contact in routing_table.iter() {
            if contact.id() == &root {
                continue;
            }
            let reachable = contact.is_valid() && node_entries.contains_key(contact.id());
            let depth = shared_prefix_length(&root, contact.id()) as usize;
            if depth >= last {
                close.push(CloseNode {
                    id: *contact.id(),
                    reachable,
                });
                continue;
            }
            far[depth].present = true;
            if reachable && selected[depth].is_none_or(|best| is_nearer(contact, best).is_lt()) {
                selected[depth] = Some(contact);
            }
        }
        for (bucket, contact) in far.iter_mut().zip(selected) {
            bucket.via = contact.map(|contact| *contact.id());
        }

        derive_key_routes(root, &far, &close)
    }

    /// Derives the entries and sends the differences to the forwarding tier.
    pub fn update<'a, RT, R, const BUCKET_SIZE: usize>(
        &mut self,
        root: NodeId,
        routing_table: &'a RT,
        node_entries: &HashMap<NodeId, NodeIdEntry>,
        runtime: &R,
    ) where
        RT: RoutingTable<'a, BUCKET_SIZE>,
        R: UseCaseRuntime,
    {
        let routes = Self::derive::<_, BUCKET_SIZE>(root, routing_table, node_entries);
        let derived: HashMap<KeySubnet, KeyAction> = routes
            .iter()
            .filter_map(|(subnet, target)| {
                let action = match target {
                    KeyTarget::Local => KeyAction::Local,
                    KeyTarget::Via(contact) => KeyAction::reaching(node_entries.get(contact)?),
                    // no entry: the packets are dropped instead of being misdelivered
                    KeyTarget::Unroutable => return None,
                };
                Some((*subnet, action))
            })
            .collect();
        self.routes = routes;

        // new entries first: a split subnet stays reachable via its parts
        for (destination, action) in &derived {
            if self.installed.get(destination) != Some(action) {
                let entry = KeyEntry {
                    destination: *destination,
                    action: action.clone(),
                };
                tracing::debug!(target: "derive_key_routing_entries", %entry, "replace entry");
                runtime.update_fwd_tables(KeyTableUpdate::Replace(entry));
            }
        }
        for destination in self.installed.keys() {
            if !derived.contains_key(destination) {
                tracing::debug!(target: "derive_key_routing_entries", %destination, "remove entry");
                runtime.update_fwd_tables(KeyTableUpdate::Remove(*destination));
            }
        }

        self.installed = derived;
    }
}

/// Proximity neighbor selection: the contact with the shorter path, then the lower id.
fn is_nearer(a: &Contact, b: &Contact) -> Ordering {
    let length = |contact: &Contact| contact.path().map_or(usize::MAX, |path| path.size());
    length(a).cmp(&length(b)).then_with(|| a.id().cmp(b.id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            ConnectionId,
            InterfaceId,
            NodeIdSubnet,
            Output,
            Path,
            SafeStateSeqNr,
            UnderlayNeighborId,
            protocol_event::forwarding::{
                ForwardingTablesUpdate,
                NodeIdForwardingEntry,
            },
            routing_table::SingleBucketRT,
        },
        runtime::testing::TestingUseCaseRuntime,
    };

    const BUCKET_SIZE: usize = 20;

    fn root() -> NodeId {
        NodeId::with_msb(0b1000_0000)
    }
    fn neighbor() -> NodeId {
        NodeId::with_msb(0b1100_0000)
    }
    fn ulnid() -> UnderlayNeighborId {
        UnderlayNeighborId {
            interface_id: InterfaceId::try_from(1).unwrap(),
            connection_id: ConnectionId(0),
        }
    }

    fn key_updates(runtime: &TestingUseCaseRuntime) -> Vec<KeyTableUpdate> {
        runtime
            .output()
            .filter_map(|output| match output {
                Output::UpdateForwardingTables(ForwardingTablesUpdate::KeyTableUpdate(update)) => {
                    Some(update)
                }
                _ => None,
            })
            .collect()
    }

    fn table_with_neighbor() -> SingleBucketRT<BUCKET_SIZE> {
        let mut table = SingleBucketRT::<BUCKET_SIZE>::new(root());
        let contact = Contact::new(Path::from(neighbor()), SafeStateSeqNr::try_from(1).unwrap());
        table.add(contact).unwrap();
        table
    }

    fn neighbor_entry() -> HashMap<NodeId, NodeIdEntry> {
        HashMap::from([(
            neighbor(),
            NodeIdEntry::Forward(NodeIdForwardingEntry {
                destination: NodeIdSubnet::new(neighbor()),
                next_hop: ulnid(),
            }),
        )])
    }

    #[test]
    fn isolated_node_delivers_all_keys_locally() {
        let _clock = crate::tests::TestClock::new();
        let runtime = TestingUseCaseRuntime::default();
        let mut keys = KeyRoutingEntries::default();

        keys.update::<_, _, BUCKET_SIZE>(
            root(),
            &SingleBucketRT::<BUCKET_SIZE>::new(root()),
            &HashMap::new(),
            &runtime,
        );

        assert_eq!(
            key_updates(&runtime),
            vec![KeyTableUpdate::Replace(KeyEntry {
                destination: KeySubnet::ALL,
                action: KeyAction::Local,
            })]
        );
    }

    #[test]
    fn keys_of_neighbor_are_forwarded_and_restored_on_removal() {
        let _clock = crate::tests::TestClock::new();
        let runtime = TestingUseCaseRuntime::default();
        let mut keys = KeyRoutingEntries::default();
        let empty = SingleBucketRT::<BUCKET_SIZE>::new(root());
        keys.update::<_, _, BUCKET_SIZE>(root(), &empty, &HashMap::new(), &runtime);
        let _ = key_updates(&runtime);

        keys.update::<_, _, BUCKET_SIZE>(
            root(),
            &table_with_neighbor(),
            &neighbor_entry(),
            &runtime,
        );

        // root 10..., neighbor 11...: the half 1... is split at the second bit,
        // keys 0... are owned by the lower root
        let mut entries: Vec<_> = keys.entries().collect();
        entries.sort_by_key(|entry| entry.destination);
        let own = KeySubnet::new(root(), 2);
        let neighbors = KeySubnet::new(neighbor(), 2);
        let lower_half = KeySubnet::new(NodeId::ZERO, 1);
        assert_eq!(entries.len(), 3, "{entries:?}");
        for entry in &entries {
            let expected = if entry.destination == neighbors {
                KeyAction::Forward { next_hop: ulnid() }
            } else {
                assert!(entry.destination == own || entry.destination == lower_half);
                KeyAction::Local
            };
            assert_eq!(entry.action, expected, "{}", entry.destination);
        }
        let updates = key_updates(&runtime);
        assert!(
            updates.contains(&KeyTableUpdate::Remove(KeySubnet::ALL)),
            "the whole key space is no longer local: {updates:?}"
        );
        // replacements are sent before removals
        assert!(matches!(updates.last(), Some(KeyTableUpdate::Remove(_))));

        assert_eq!(
            keys.route_of(&neighbor()),
            Some((neighbors, KeyTarget::Via(neighbor())))
        );
        assert_eq!(keys.route_of(&root()), Some((own, KeyTarget::Local)));

        keys.update::<_, _, BUCKET_SIZE>(root(), &empty, &HashMap::new(), &runtime);
        assert_eq!(
            keys.entries().collect::<Vec<_>>(),
            vec![KeyEntry {
                destination: KeySubnet::ALL,
                action: KeyAction::Local,
            }]
        );
    }

    #[test]
    fn keys_of_contact_without_node_entry_have_no_entry() {
        let _clock = crate::tests::TestClock::new();
        let runtime = TestingUseCaseRuntime::default();
        let mut keys = KeyRoutingEntries::default();

        // e.g., the path to the neighbor is not established in the forwarding tier
        keys.update::<_, _, BUCKET_SIZE>(root(), &table_with_neighbor(), &HashMap::new(), &runtime);

        let neighbors = KeySubnet::new(neighbor(), 2);
        assert!(
            keys.entries()
                .all(|entry| entry.destination != neighbors && entry.action == KeyAction::Local),
            "packets to the neighbor's keys are dropped instead of being delivered locally"
        );
        assert_eq!(
            keys.route_of(&neighbor()),
            Some((neighbors, KeyTarget::Unroutable))
        );
    }
}
