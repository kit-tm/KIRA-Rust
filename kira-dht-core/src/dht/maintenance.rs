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
    Draining,
    FALLBACK_ATTEMPTS,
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
    /// closer, it becomes root: the entry drains until the contact confirms that it holds
    /// it (DHT-24).
    pub(super) fn contact_appeared(&mut self, contact: &Contact) {
        let k = self.config.redundancy;
        let keys: Vec<(KeyId, bool)> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            let local = overlay.local().id;
            self.store
                .entries(self.now)
                .filter_map(|(key, _)| {
                    let contact_closer = distance(&contact.id, key) < distance(&local, key);
                    // root before the contact appeared
                    let was_root = overlay.closer_than(key, &local) == usize::from(contact_closer);
                    // the contact is already among the contacts; this node doesn't count
                    (was_root && overlay.closer_than(key, &contact.id) < k)
                        .then_some((*key, contact_closer))
                })
                .collect()
        };
        if !keys.is_empty() {
            tracing::debug!(contact = %contact.id, entries = keys.len(), "Restoring at new contact");
        }
        for (key, handoff) in keys {
            if handoff {
                let draining = Draining {
                    to: contact.address,
                    fallback: false,
                };
                self.draining.insert(key, draining);
            }
            let task = Scheduled::Restore {
                to: contact.address,
                key,
                handoff,
            };
            self.schedule(Duration::ZERO, task);
        }
    }

    /// Restores every entry this node is a replica of at the other *k*−1 replicas, unless a
    /// restore with the current revision was sent or received within the restore interval
    /// (DHT-14). Digests first; values only as needed (DHT-15).
    ///
    /// Draining entries whose hand-off failed are restored regardless, and the closest
    /// replica confirms that it holds them (DHT-24).
    pub(super) fn periodic_restore(&mut self) {
        self.settle_draining();
        let fallbacks: Vec<KeyId> = self
            .draining
            .iter()
            .filter(|(_, draining)| draining.fallback)
            .map(|(key, _)| *key)
            .collect();
        for key in &fallbacks {
            self.restore_draining(*key);
        }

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
                .filter(|(key, _)| !fallbacks.contains(key))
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

    /// Restores the draining entry `key` at the *k* closest contacts to it with a digest;
    /// the closest acknowledges it once it holds the entry, which ends the draining
    /// (DHT-24).
    pub(super) fn restore_draining(&mut self, key: KeyId) {
        let replicas: Vec<std::net::Ipv6Addr> = match self.overlay.as_ref() {
            Some(overlay) => overlay
                .closest(&key, self.config.redundancy)
                .into_iter()
                .map(|contact| contact.address)
                .collect(),
            None => return,
        };
        let Some((closest, others)) = replicas.split_first() else {
            return;
        };
        self.store.mark_restored(&key, self.now);
        let chunks = self.restores(key, &Units::All, true, true);
        self.request_restores(*closest, key, chunks, FALLBACK_ATTEMPTS, true);
        for replica in others {
            self.restore(*replica, key, &Units::All);
        }
    }

    /// Removes expired entries (including tombstones) (DHT-16), and entries this node is
    /// no replica of anymore (dislodgement, DHT-17), unless they drain (DHT-24).
    pub(super) fn collect(&mut self) {
        let now = self.now;
        let expired = self.store.collect(now);
        self.settle_draining();

        let mut dislodged = 0;
        if let Some(overlay) = self.overlay.as_ref() {
            // a draining entry may be the only copy
            let keys: Vec<KeyId> = self
                .store
                .entries(now)
                .map(|(key, _)| *key)
                .filter(|key| !self.draining.contains_key(key))
                .filter(|key| !overlay.is_replica(key, self.config.redundancy))
                .collect();
            dislodged = keys.len();
            for key in keys {
                self.store.remove(&key);
            }
        }
        if expired + dislodged > 0 {
            tracing::debug!(
                expired,
                dislodged,
                stored = self.store.len(),
                "Collected entries"
            );
        }
    }
}
