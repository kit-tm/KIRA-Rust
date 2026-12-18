//! The holding state of the entries this node holds (docs/dht-proto.md, Sections 5.2
//! and 13).
//!
//! ROOT and REPLICA follow from the overlay view and are never stored. DRAINING and
//! DISLODGED depend on what closer nodes confirmed, so they are kept here. Two invariants
//! hold after every input and timer:
//!
//! * H1: every held entry is ROOT, REPLICA, DRAINING or DISLODGED ([Dht::reestablish]).
//! * H2: an entry becomes DISLODGED only by a [Confirmation] of its draining, which only
//!   [Draining::confirm] creates.
//!
//! An entry drains while this node is neither root nor replica of its key: the handover
//! passes it to the closest contact, which confirms once it holds the entry. Only the
//! acknowledgement of the latest handover or fallback Sync confirms, so a late
//! acknowledgement of an earlier one, which may lack values obtained since, doesn't.

use std::{
    collections::BTreeSet,
    net::Ipv6Addr,
};

use super::{
    Dht,
    Scheduled,
    acked_sync::SyncReason,
    forwarding::FORWARD_DELAY,
};
use crate::{
    api::Role,
    key::KeyId,
    util::jitter,
};

/// The stored holding state of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holding {
    /// Kept until the closest contact confirms that it holds the entry.
    Draining(Draining),
    /// This node is no replica, and a closer node holds the entry: deleted by the next
    /// collect.
    Dislodged(Confirmation),
}

/// The handover of an entry this node is neither root nor replica of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Draining {
    /// The latest handover or fallback Sync: only its acknowledgement confirms.
    generation: u64,
    /// The contact the latest Sync went to; [`None`] before the first one.
    target: Option<Ipv6Addr>,
    /// Whether the handover carries the values: this node was ROOT right before, so the
    /// target likely lacks the entry.
    values: bool,
}

/// A closer node confirmed that it holds a draining entry.
///
/// The only way to make an entry DISLODGED (H2); only [Draining::confirm] creates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Confirmation(());

impl Draining {
    /// Whether the acknowledgement by `from` of the Sync `generation` confirms the draining.
    fn confirm(self, from: Ipv6Addr, generation: u64) -> Option<Confirmation> {
        (self.generation == generation && self.target == Some(from)).then_some(Confirmation(()))
    }
}

impl Dht {
    /// The draining state of `key`, if it drains.
    fn draining(&self, key: &KeyId) -> Option<Draining> {
        match self.holding.get(key) {
            Some(Holding::Draining(draining)) => Some(*draining),
            _ => None,
        }
    }

    /// The draining entries.
    pub(super) fn draining_keys(&self) -> Vec<KeyId> {
        self.holding
            .iter()
            .filter(|(_, holding)| matches!(holding, Holding::Draining(_)))
            .map(|(key, _)| *key)
            .collect()
    }

    /// A new generation of handover Syncs: acknowledgements of all earlier ones don't
    /// confirm anymore.
    fn next_generation(&mut self) -> u64 {
        self.handovers += 1;
        self.handovers
    }

    /// → DRAINING: keeps `key` until the closest contact confirms that it holds it.
    ///
    /// The handover goes out after `jitter(FORWARD_DELAY)` plus the churn delay, like a
    /// forward; the elements of the entry received meanwhile join it. It carries the
    /// values if this node was ROOT right before (`values`).
    fn start_draining(&mut self, key: KeyId, values: bool) {
        let generation = self.next_generation();
        let draining = Draining {
            generation,
            target: None,
            values,
        };
        self.holding.insert(key, Holding::Draining(draining));
        let delay = jitter(&mut self.rng, FORWARD_DELAY);
        self.schedule(delay, Scheduled::Handover { key, generation });
    }

    /// Runs the scheduled first handover of `key`, unless the draining ended or restarted
    /// meanwhile.
    pub(super) fn run_handover(&mut self, key: KeyId, generation: u64) {
        if self
            .draining(&key)
            .is_some_and(|draining| draining.generation == generation)
        {
            self.handover(key);
        }
    }

    /// Sends the acknowledged handover Sync of the draining entry `key` to the closest
    /// contact to it, the target; its acknowledgement confirms the draining.
    ///
    /// Each re-replication round sends it again, regardless of suppression, to the then
    /// closest contact: this node is no replica and doesn't know the replicas well.
    pub(super) fn handover(&mut self, key: KeyId) {
        let Some(target) = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.closest(&key, 1).first().map(|c| c.address))
        else {
            return;
        };
        let generation = self.next_generation();
        let Some(Holding::Draining(draining)) = self.holding.get_mut(&key) else {
            return;
        };
        draining.generation = generation;
        draining.target = Some(target);
        let values = draining.values;
        let reason = SyncReason::Handover { generation, values };
        self.sync_acknowledged(target, key, reason);
    }

    /// `from` acknowledged the handover Sync `generation` of `key`: DRAINING → DISLODGED if
    /// it is the latest one.
    pub(super) fn confirmed(&mut self, key: KeyId, from: Ipv6Addr, generation: u64) {
        let Some(confirmation) = self
            .draining(&key)
            .and_then(|draining| draining.confirm(from, generation))
        else {
            return;
        };
        tracing::debug!(%key, %from, "Handed over an entry");
        self.holding.insert(key, Holding::Dislodged(confirmation));
    }

    /// This node obtained values of `key` that may be newer than what a closer node
    /// confirmed or is about to: DISLODGED → DRAINING, and a draining restarts its
    /// handover.
    pub(super) fn obtained_values(&mut self, key: KeyId) {
        match self.holding.get(&key) {
            Some(Holding::Dislodged(_)) => self.start_draining(key, false),
            Some(Holding::Draining(draining)) => self.start_draining(key, draining.values),
            None => {}
        }
    }

    /// Removes the DISLODGED entries from the holding state and returns their keys, for
    /// the collect to delete them.
    pub(super) fn take_dislodged(&mut self) -> Vec<KeyId> {
        let dislodged: Vec<KeyId> = self
            .holding
            .iter()
            .filter(|(_, holding)| matches!(holding, Holding::Dislodged(_)))
            .map(|(key, _)| *key)
            .collect();
        for key in &dislodged {
            self.holding.remove(key);
        }
        dislodged
    }

    /// Number of draining entries.
    pub(super) fn draining_count(&self) -> usize {
        self.holding
            .values()
            .filter(|holding| matches!(holding, Holding::Draining(_)))
            .count()
    }

    /// The held entries this node is root of: all of them without kirad.
    pub(super) fn roots(&self) -> BTreeSet<KeyId> {
        self.store
            .entries(self.now)
            .map(|(key, _)| *key)
            .filter(|key| self.overlay.as_ref().is_none_or(|o| o.is_root(key)))
            .collect()
    }

    /// Re-establishes H1 after an event; `was_root` are the entries this node was root of
    /// before it, if the event changed the overlay view.
    ///
    /// * The holding state ends for entries this node doesn't hold anymore, and when it is
    ///   root or replica again: DRAINING → ROOT or REPLICA, DISLODGED → ROOT or REPLICA.
    /// * Every entry this node is neither root nor replica of starts draining unless a
    ///   closer node confirmed it, whatever its state was before, also one it just
    ///   received: ROOT or REPLICA → DRAINING.
    pub(super) fn reestablish(&mut self, was_root: &BTreeSet<KeyId>) {
        let (store, overlay, now) = (&self.store, self.overlay.as_ref(), self.now);
        let k = self.config.redundancy;
        self.holding.retain(|key, _| {
            overlay.is_some_and(|overlay| {
                store.get(key, now).is_some()
                    && !overlay.is_root(key)
                    && !overlay.is_replica(key, k)
            })
        });
        let undrained: Vec<KeyId> = self
            .store
            .entries(self.now)
            .map(|(key, _)| *key)
            .filter(|key| !self.holding.contains_key(key) && self.is_no_replica(key))
            .collect();
        for key in undrained {
            self.start_draining(key, was_root.contains(&key));
        }
    }

    /// Whether this node is neither root nor replica of `key`; never without kirad.
    fn is_no_replica(&self, key: &KeyId) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| {
            !overlay.is_root(key) && !overlay.is_replica(key, self.config.redundancy)
        })
    }

    /// H1: every entry this node is neither root nor replica of drains or was confirmed.
    pub(super) fn holding_consistent(&self) -> bool {
        self.store
            .entries(self.now)
            .all(|(key, _)| !self.is_no_replica(key) || self.holding.contains_key(key))
    }

    /// The holding state of the held entry `key`, for diagnostics.
    pub(super) fn role(&self, key: &KeyId) -> Role {
        match (&self.overlay, self.holding.get(key)) {
            // without kirad, this node is the root of every key
            (None, _) => Role::Root,
            (Some(overlay), _) if overlay.is_root(key) => Role::Root,
            (_, Some(Holding::Draining(_))) => Role::Draining,
            (_, Some(Holding::Dislodged(_))) => Role::Dislodged,
            (Some(overlay), None) if overlay.is_replica(key, self.config.redundancy) => {
                Role::Replica
            }
            // H1 is established after every event
            _ => Role::Draining,
        }
    }
}
