//! Forwarding (docs/dht-proto.md, Section 12.3), reactive and delayed: a replica passes
//! received values on towards the root, which its sender may not know.

use std::{
    collections::BTreeSet,
    net::Ipv6Addr,
    time::Duration,
};

use kira_r2kad::domain::NodeId;

use super::{
    Dht,
    Scheduled,
};
use crate::{
    key::KeyId,
    rpc::Origin,
    units::Units,
    util::jitter,
};

/// Delay of forwarding received elements, jittered: the elements of a key that
/// arrive in several datagrams are forwarded at once.
pub(super) const FORWARD_DELAY: Duration = Duration::from_secs(3);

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

    /// Syncs the received `units` of `key` one-way at the contacts closer to the key and
    /// the *k* closest contacts, except the senders `from`, if this node is a replica and
    /// knows a closer node to the key.
    ///
    /// Nodes holding the revision pull nothing and stop the forwarding. A node that is no
    /// replica of the key drains the entry instead.
    pub(super) fn forward(&mut self, key: KeyId, units: &Units, from: &BTreeSet<NodeId>) {
        let k = self.config.redundancy;
        let targets: Vec<Ipv6Addr> = match &self.overlay {
            Some(overlay) if overlay.next_hop(&key).is_none() => {
                tracing::debug!(%key, "Not forwarding received elements: no closer node known");
                return;
            }
            // it drains the entry instead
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
}
