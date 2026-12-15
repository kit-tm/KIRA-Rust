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
    Drain,
    Draining,
    FALLBACK_ATTEMPTS,
    FORWARD_DELAY,
    Scheduled,
};
use crate::{
    key::KeyId,
    overlay::{
        Contact,
        distance,
    },
    store::Units,
    util::jitter,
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
                    kind: Drain::HandOff,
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
    ///
    /// A dislodged entry is only restored at the closest contact: this node is no replica.
    pub(super) fn restore_draining(&mut self, key: KeyId) {
        let n = match self.draining.get(&key).map(|draining| draining.kind) {
            Some(Drain::Dislodge) => 1,
            _ => self.config.redundancy,
        };
        let replicas: Vec<std::net::Ipv6Addr> = match self.overlay.as_ref() {
            Some(overlay) => overlay
                .closest(&key, n)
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
    /// no replica of anymore once a closer node confirmed to hold them (dislodgement,
    /// DHT-17). The other entries this node is no replica of start draining (DHT-24).
    pub(super) fn collect(&mut self) {
        let now = self.now;
        let expired = self.store.collect(now);
        self.reconcile_draining();

        let dislodged: Vec<KeyId> = self.dislodged.iter().copied().collect();
        for key in &dislodged {
            self.store.remove(key);
        }
        self.dislodged.clear();
        if expired + dislodged.len() > 0 {
            tracing::debug!(
                expired,
                dislodged = dislodged.len(),
                draining = self.draining.len(),
                stored = self.store.len(),
                "Collected entries"
            );
        }
    }

    /// Brings the entries this node is no replica of in line with DHT-24: every one that
    /// a closer node hasn't confirmed to hold yet drains, whatever role this node had,
    /// also an entry it just received. Draining ends as by [Dht::settle_draining].
    pub(super) fn reconcile_draining(&mut self) {
        self.settle_draining();
        let undrained: Vec<KeyId> = match self.overlay.as_ref() {
            Some(overlay) => self
                .store
                .entries(self.now)
                .map(|(key, _)| *key)
                .filter(|key| !self.draining.contains_key(key) && !self.dislodged.contains(key))
                .filter(|key| !overlay.is_root(key))
                .filter(|key| !overlay.is_replica(key, self.config.redundancy))
                .collect(),
            None => return,
        };
        for key in undrained {
            self.start_draining(key);
        }
    }

    /// Drains the entry `key` this node is no replica of: it keeps it until the closest
    /// node it knows to the key confirmed that it holds it (DHT-17, DHT-24).
    ///
    /// The first acknowledged digest goes out after `jitter(FORWARD_DELAY)` plus the churn
    /// delay, like a forward (DHT-22); the elements of the entry received meanwhile join it.
    fn start_draining(&mut self, key: KeyId) {
        let Some(closest) = self.overlay.as_ref().and_then(|overlay| {
            overlay
                .closest(&key, 1)
                .first()
                .map(|contact| contact.address)
        }) else {
            return;
        };
        let draining = Draining {
            kind: Drain::Dislodge,
            to: closest,
            fallback: true,
        };
        self.draining.insert(key, draining);
        let delay = jitter(&mut self.rng, FORWARD_DELAY);
        self.schedule(delay, Scheduled::Drain { key });
    }

    /// Whether every entry this node is no replica of drains or was confirmed by a
    /// closer node: no other entry becomes dislodged (DHT-24).
    pub(super) fn roles_consistent(&self) -> bool {
        let Some(overlay) = self.overlay.as_ref() else {
            return true;
        };
        self.store.entries(self.now).all(|(key, _)| {
            overlay.is_root(key)
                || overlay.is_replica(key, self.config.redundancy)
                || self.draining.contains_key(key)
                || self.dislodged.contains(key)
        })
    }
}
