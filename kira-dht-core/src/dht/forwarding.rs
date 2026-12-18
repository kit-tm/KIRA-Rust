//! Forwarding (docs/dht-proto.md, Section 12.3), reactive and delayed: a replica passes
//! values it received by an acknowledged Sync on to its closest contact, towards the root,
//! which its sender may not know.

use std::collections::BTreeSet;

use kira_r2kad::domain::NodeId;

use super::{
    Dht,
    Scheduled,
    acked_sync::SyncReason,
    config::FORWARD_DELAY,
};
use crate::{
    key::KeyId,
    rpc::Origin,
    units::Units,
    util::jitter,
};

impl Dht {
    /// Forwards the `units` of `key` this node received from `from` after
    /// `jitter(FORWARD_DELAY)` plus the churn delay.
    ///
    /// The node that sent the entry may not know the root: otherwise the entry would wait
    /// for the re-replication of a node that knows it, which the syncs of the sender keep
    /// suppressing. Elements of the key received meanwhile join the forward.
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

    /// Syncs a digest of the received `units` of `key` at the closest contact to the key,
    /// asking it to acknowledge, if this node is a replica, knows a closer node and the
    /// closest isn't one of the senders `from`.
    ///
    /// The closest contact forwards in turn what it pulls, so the values pass from contact
    /// to contact until a node that holds them or the root. The root replicates them
    /// one-way at its other replicas, except the senders, which pull what they lack and
    /// forward nothing. A node that is no replica of the key drains the entry instead; a
    /// sender that is the closest contact knows better.
    pub(super) fn forward(&mut self, key: KeyId, units: &Units, from: &BTreeSet<NodeId>) {
        if self.overlay.is_root(&key) {
            let replicas: Vec<_> = self
                .overlay
                .other_replicas(&key, self.config.redundancy)
                .into_iter()
                .filter(|contact| !from.contains(&contact.id))
                .map(|contact| contact.address)
                .collect();
            tracing::debug!(%key, ?replicas, "Replicating received elements");
            for replica in replicas {
                self.sync_one_way(replica, key, units);
            }
            return;
        }
        if !self.overlay.is_replica(&key, self.config.redundancy) {
            return;
        }
        let Some(closest) = self.overlay.closest(&key, 1).first().copied() else {
            return;
        };
        if from.contains(&closest.id) {
            tracing::debug!(%key, "Not forwarding received elements: the closest node sent them");
            return;
        }
        let target = closest.address;
        tracing::debug!(%key, %target, "Forwarding received elements");
        self.sync_units_acknowledged(target, key, units, SyncReason::Forward);
    }
}
