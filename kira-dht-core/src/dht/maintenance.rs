//! Keeping the entries at their replicas. The following tasks are done:
//! * __Restores on churn__
//! * __Periodic restores
//! * __Expiry__: Every node deletes entries after the end of their lifetime,
//!   including tombstones.
//! * __Dislodgement__: A node deletes an entry once it is no replica of the
//!   key anymore (DHT-17). The check runs with the periodic expiry, not on
//!   every contact event, to avoid flapping.

use std::time::Duration;

use super::{
    Dht,
    Scheduled,
};
use crate::{
    key::KeyId,
    overlay::{
        Contact,
        distance,
    },
    store::Units,
};

impl Dht {
    /// A valid contact appeared: the root of an entry restores it at the contact if the
    /// contact is among the *k* closest contacts to the key (DHT-13).
    ///
    /// The restore is acknowledged and repeated, as the contact's DHT module may not be up
    /// yet.
    ///
    /// Nodes that weren't root don't push entries to closer nodes. If the contact is
    /// closer, it becomes root.
    pub(super) fn contact_appeared(&mut self, contact: &Contact) {
        let k = self.config.redundancy;
        let keys: Vec<KeyId> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            let local = overlay.local().id;
            self.store
                .entries(self.now)
                .map(|(key, _)| *key)
                .filter(|key| {
                    let contact_closer = distance(&contact.id, key) < distance(&local, key);
                    // root before the contact appeared
                    let was_root = overlay.closer_than(key, &local) == usize::from(contact_closer);
                    // the contact is already among the contacts; this node doesn't count
                    was_root && overlay.closer_than(key, &contact.id) < k
                })
                .collect()
        };
        if !keys.is_empty() {
            tracing::debug!(contact = %contact.id, entries = keys.len(), "Restoring at new contact");
        }
        for key in keys {
            let task = Scheduled::Restore {
                to: contact.address,
                key,
            };
            self.schedule(Duration::ZERO, task);
        }
    }

    /// Restores every entry this node is a replica of at the other *k*−1 replicas, unless a
    /// restore with the current revision was sent or received within the restore interval
    /// (DHT-14). Digests first; values only as needed (DHT-15).
    pub(super) fn periodic_restore(&mut self) {
        let now = self.now;
        let interval = self.config.restore_interval;
        let k = self.config.redundancy;
        let restores: Vec<(KeyId, Vec<std::net::Ipv6Addr>)> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            let store = &self.store;
            store
                .entries(now)
                .filter(|(key, _)| !store.restored_within(key, interval, now))
                .map(|(key, _)| {
                    let replicas = overlay
                        .other_replicas(key, k)
                        .into_iter()
                        .map(|contact| contact.address)
                        .collect();
                    (*key, replicas)
                })
                .filter(|(_, replicas): &(KeyId, Vec<_>)| !replicas.is_empty())
                .collect()
        };
        for (key, replicas) in restores {
            self.store.mark_restored(&key, now);
            for replica in replicas {
                self.restore(replica, key, &Units::All);
            }
        }
    }

    /// Removes expired entries (including tombstones) (DHT-16), and entries this node is
    /// no replica of anymore (dislodgement, DHT-17).
    pub(super) fn collect(&mut self) {
        let now = self.now;
        let store = &mut self.store;
        let expired = store.collect(now);

        let mut dislodged = 0;
        if let Some(overlay) = self.overlay.as_ref() {
            let keys: Vec<KeyId> = store
                .entries(now)
                .map(|(key, _)| *key)
                .filter(|key| !overlay.is_replica(key, self.config.redundancy))
                .collect();
            dislodged = keys.len();
            for key in keys {
                store.remove(&key);
            }
        }
        if expired + dislodged > 0 {
            tracing::debug!(
                expired,
                dislodged,
                stored = store.len(),
                "Collected entries"
            );
        }
    }
}
