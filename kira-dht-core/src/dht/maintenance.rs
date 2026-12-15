//! Keeping the entries at their replicas while nodes come and go (docs/dht-proto.md,
//! Sections 12, 13 and 15):
//!
//! * __Seeding__ (reactive): the root gives an entry to a contact that appeared among
//!   the replicas; to a closer one, it transfers the entry.
//! * __Forwarding__ (reactive, delayed): a replica passes received values on towards the
//!   root.
//! * __Re-replication__ (periodic): replicas exchange digests of their entries; draining
//!   entries get their confirmation this way after a failed transfer.
//! * __Collect__ (periodic): expired entries and dislodged entries are deleted.

use std::{
    collections::BTreeSet,
    net::Ipv6Addr,
    time::Duration,
};

use kira_r2kad::domain::NodeId;

use super::{
    Dht,
    Scheduled,
    holding::Draining,
    sync::SyncReason,
};
use crate::{
    key::KeyId,
    overlay::{
        Contact,
        distance,
    },
    rpc::Origin,
    store::Units,
    util::jitter,
};

/// Delay of forwarding received elements, jittered (DHT-22): the elements of a key that
/// arrive in several datagrams are forwarded at once.
pub(super) const FORWARD_DELAY: Duration = Duration::from_secs(3);

impl Dht {
    /// A valid contact appeared: the root of an entry seeds it at the contact if the
    /// contact is among the *k* closest contacts to the key (DHT-13).
    ///
    /// Nodes that weren't root don't push entries to appearing contacts. If the contact is
    /// closer, it is the new root: this node transfers the entry and keeps it until the
    /// contact confirms that it holds it (DHT-24).
    pub(super) fn seed(&mut self, contact: &Contact) {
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
            tracing::debug!(contact = %contact.id, entries = keys.len(), "Seeding a new contact");
        }
        for (key, transfer) in keys {
            if transfer {
                self.start_transfer(key, contact.address);
            }
            let task = Scheduled::Seed {
                to: contact.address,
                key,
            };
            self.schedule(Duration::ZERO, task);
        }
    }

    /// Runs a scheduled seeding of `key` at `to`: the transfer if `to` is the target of
    /// the transfer of the entry.
    pub(super) fn run_seed(&mut self, to: Ipv6Addr, key: KeyId) {
        let reason = match self.draining(&key) {
            Some(Draining::Transfer { target, .. }) if target == to => SyncReason::Transfer,
            _ => SyncReason::Seeding,
        };
        self.sync_acknowledged(to, key, reason);
    }

    /// Forwards the `units` of `key` this node received from `from` after
    /// `jitter(FORWARD_DELAY)` plus the churn delay (DHT-22).
    ///
    /// The node that sent the entry may not know the root: otherwise the entry would wait
    /// for the re-replication of a node that knows it, which the syncs of the sender keep
    /// suppressing (DHT-14). Elements of the key received meanwhile join the forward.
    pub(super) fn forward_received(&mut self, from: Origin, key: KeyId, units: &Units) {
        let pending = self.scheduled.iter_mut().find_map(|(_, task)| match task {
            Scheduled::Forward {
                key: scheduled,
                units,
                from,
            } if *scheduled == key => Some((units, from)),
            _ => None,
        });
        if let Some((scheduled, senders)) = pending {
            *scheduled = match (std::mem::replace(scheduled, Units::All), units) {
                (Units::Pairs(mut pairs), Units::Pairs(more)) => {
                    pairs.extend(more.iter().cloned());
                    Units::Pairs(pairs)
                }
                _ => Units::All,
            };
            senders.insert(from.id);
            return;
        }
        let delay = jitter(&mut self.rng, FORWARD_DELAY);
        let task = Scheduled::Forward {
            key,
            units: units.clone(),
            from: BTreeSet::from([from.id]),
        };
        self.schedule(delay, task);
    }

    /// Syncs the received `units` of `key` one-way at the contacts closer to the key and
    /// the *k* closest contacts, except the senders `from`, if this node is a replica and
    /// knows a closer node to the key (DHT-22).
    ///
    /// Nodes holding the revision pull nothing and stop the forwarding. A node that is no
    /// replica of the key drains the entry instead (DHT-24).
    pub(super) fn forward(&mut self, key: KeyId, units: &Units, from: &BTreeSet<NodeId>) {
        let k = self.config.redundancy;
        let targets: Vec<Ipv6Addr> = match &self.overlay {
            Some(overlay) if overlay.next_hop(&key).is_none() => {
                tracing::debug!(%key, "Not forwarding received elements: no closer node known");
                return;
            }
            // it drains the entry instead (DHT-24)
            Some(overlay) if !overlay.is_replica(&key, k) => return,
            Some(overlay) => overlay
                .forward_targets(&key, k)
                .into_iter()
                .filter(|contact| !from.contains(&contact.id))
                .map(|contact| contact.address)
                .collect(),
            None => return,
        };
        tracing::debug!(%key, ?targets, "Forwarding received elements");
        for target in targets {
            self.sync_one_way(target, key, units);
        }
    }

    /// Syncs every entry this node is a replica of at the other *k*−1 replicas with a
    /// digest, unless a sync with the current revision was sent or received within the
    /// restore interval (DHT-14).
    ///
    /// Draining entries whose confirmation falls back to re-replication are synced
    /// regardless, and the closest contact confirms that it holds them (DHT-24).
    pub(super) fn re_replicate(&mut self) {
        self.settle_holding();
        let fallbacks = self.draining_fallbacks();
        for key in &fallbacks {
            self.sync_draining(*key);
        }

        let now = self.now;
        let interval = self.config.restore_interval;
        let k = self.config.redundancy;
        let syncs: Vec<(KeyId, Vec<Ipv6Addr>)> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            let store = &self.store;
            store
                .entries(now)
                .filter(|(key, _)| !fallbacks.contains(key))
                .filter(|(key, _)| !store.synced_within(key, interval, now))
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
        for (key, replicas) in syncs {
            self.store.mark_synced(&key, now);
            for replica in replicas {
                self.sync_one_way(replica, key, &Units::All);
            }
        }
    }

    /// Syncs the draining entry `key` with a digest at the *k* closest contacts to it; the
    /// closest acknowledges it once it holds the entry, which confirms the draining
    /// (DHT-24).
    ///
    /// A dislodged entry is only synced at the closest contact: this node is no replica.
    pub(super) fn sync_draining(&mut self, key: KeyId) {
        let n = match self.draining(&key) {
            Some(Draining::Dislodge) => 1,
            Some(Draining::Transfer { .. }) => self.config.redundancy,
            None => return,
        };
        let replicas: Vec<Ipv6Addr> = match self.overlay.as_ref() {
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
        self.store.mark_synced(&key, self.now);
        self.sync_acknowledged(*closest, key, SyncReason::Fallback);
        for replica in others {
            self.sync_one_way(*replica, key, &Units::All);
        }
    }

    /// Removes expired entries (including tombstones) (DHT-16), and the dislodged entries:
    /// those this node is no replica of and that a closer node confirmed to hold
    /// (DHT-17).
    pub(super) fn collect(&mut self) {
        let now = self.now;
        let expired = self.store.collect(now);
        self.reconcile_holding();

        let dislodged = self.take_dislodged();
        for key in &dislodged {
            self.store.remove(key);
        }
        if expired + dislodged.len() > 0 {
            tracing::debug!(
                expired,
                dislodged = dislodged.len(),
                draining = self.draining_count(),
                stored = self.store.len(),
                "Collected entries"
            );
        }
    }
}
